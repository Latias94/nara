use std::collections::{HashMap, VecDeque};

use crate::shader::builtin::{FFT_OCEAN_3D, WATER_3D};
use bytemuck::{Pod, Zeroable};
use nara_asset::Handle;
use nara_core::{Affine3A, Color, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{Component, Entity, Resource, World, bevy_ecs::world::WorldId};
use nara_render_3d::{RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderImage2d, RenderTarget,
    gpu::{GpuContext, GpuWorkStatus, WgpuImageOutput, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Transform3d;

use crate::gpu::{
    GpuInitialization, SurfaceExtraction, SurfacePipeline, ViewUniform, WorldLighting,
    buffer_layout, compute_pipeline, copy_uniform, finite, grid_cell, hdr_storage_image,
    immutable_buffer, padded_mat3, rgb, sampler_entry, sampler_layout, shader_module,
    storage_image_layout, texture_entry, texture_layout, uniform_buffer, uniform_entry,
    water_elapsed,
};

/// Directional deep-water spectrum on a repeating square patch in water-local space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OceanSpectrumConfig {
    /// Number of frequency samples per axis (64, 128, or 256).
    pub resolution: u32,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum WaterWaveModel {
    #[default]
    Gerstner,
    FftSpectrum(OceanSpectrumConfig),
}

/// A finite local XZ water surface. Size is measured before wave displacement.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[require(Transform3d)]
pub struct Water3d {
    pub size: Vec2,
    pub subdivisions: u32,
    pub shallow_color: Color,
    pub deep_color: Color,
    /// Per-channel Beer-Lambert extinction in inverse world units.
    pub absorption: Vec3,
    pub foam_color: Color,
    /// Maximum perpendicular distance from the water surface that receives contact foam.
    pub foam_depth: f32,
    pub wave_model: WaterWaveModel,
    pub wave_amplitude: f32,
    /// Base wave number in radians per local unit.
    pub wave_frequency: f32,
    /// Gerstner base phase velocity in radians per virtual second, or FFT time multiplier.
    pub wave_speed: f32,
    /// Maximum distortion scale relative to the viewport dimensions.
    pub refraction_strength: f32,
    pub fresnel_f0: f32,
    pub roughness: f32,
    /// A mirrored camera's submitted output, published via [`WaterPlanarReflections`].
    /// Use a dedicated target that fills its texture with the reflected view.
    pub planar_reflection: Option<Handle<RenderImage2d>>,
    /// Mirrors the reflection UV horizontally (`1 - u`), matching standard right-handed
    /// mirrored reflection cameras. Set `false` if the reflection target is pre-flipped.
    pub planar_reflection_flip_x: bool,
    pub render_layers: RenderLayers,
}

impl Default for Water3d {
    fn default() -> Self {
        Self {
            size: Vec2::splat(20.0),
            subdivisions: 32,
            shallow_color: Color::rgb(0.06, 0.45, 0.38),
            deep_color: Color::rgb(0.008, 0.055, 0.10),
            absorption: Vec3::new(0.8, 0.30, 0.14),
            foam_color: Color::rgb(0.82, 0.95, 0.94),
            foam_depth: 0.35,
            wave_model: WaterWaveModel::Gerstner,
            wave_amplitude: 0.10,
            wave_frequency: 1.2,
            wave_speed: 1.0,
            refraction_strength: 0.025,
            fresnel_f0: 0.02,
            roughness: 0.16,
            planar_reflection: None,
            planar_reflection_flip_x: true,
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

struct Gerstner {
    phase: [f32; 3],
    speed: f32,
    amplitude: f32,
    frequency: f32,
}

impl Gerstner {
    fn new(water: &Water3d, seconds: f64) -> Self {
        let speed = finite(water.wave_speed, 1.0).clamp(-1024.0, 1024.0);
        let phase = f64::from(speed) * if seconds.is_finite() { seconds } else { 0.0 };
        let phase = if phase.is_finite() { phase } else { 0.0 };
        let max_freq = (1.0e5 / water.size.max_element().max(1.0)).min(1024.0);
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

    fn evaluate(&self, xz: Vec2) -> (Vec3, Vec3, Vec3, Vec3) {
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

impl Water3d {
    /// Samples a water body placed at the origin, with its base plane at Y=0.
    /// For a placed body, use [`Self::sample_transformed_surface`]. FFT water supplies its mean plane.
    pub fn sample_surface(&self, world_xz: Vec2, time_seconds: f32) -> WaterSurfaceSample {
        self.sample_transformed_surface(Affine3A::IDENTITY, world_xz, f64::from(time_seconds))
            .unwrap_or(WaterSurfaceSample {
                height: 0.0,
                normal: Vec3::Y,
                velocity: Vec3::ZERO,
            })
    }

    /// Samples a placed body at horizontal world coordinates. Returns `None` when the surface
    /// cannot be projected along world Y, or the solver cannot find a local solution.
    pub fn sample_transformed_surface(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
    ) -> Option<WaterSurfaceSample> {
        self.evaluate_surface(transform, world_xz, seconds)
            .map(|(_, sample)| sample)
    }

    pub(crate) fn evaluate_surface(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
    ) -> Option<(Vec2, WaterSurfaceSample)> {
        if !transform.is_finite() || !world_xz.is_finite() || !seconds.is_finite() {
            return None;
        }
        // Match render extraction: reject singular full-affine transforms (including flattened Y scale).
        let det3 = transform.matrix3.determinant();
        if !det3.is_finite() || det3.abs() <= 1e-7 {
            return None;
        }
        let horizontal = |v: Vec3| Vec2::new(v.x, v.z);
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
        let waves =
            (self.wave_model == WaterWaveModel::Gerstner).then(|| Gerstner::new(self, seconds));
        // Reverse horizontal Gerstner displacement so a hull probe samples at its own world XZ.
        for _ in 0..16 {
            let (position, dx, dz, velocity) = waves.as_ref().map_or_else(
                || (Vec3::new(xz.x, 0.0, xz.y), Vec3::X, Vec3::Z, Vec3::ZERO),
                |waves| waves.evaluate(xz),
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
                    xz,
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

#[derive(Clone)]
struct PlanarReflection {
    device: wgpu::Device,
    output: WgpuImageOutput,
}

/// Leases for planar reflection targets rendered by a mirrored camera on the same renderer.
/// Publish its submitted output before rendering the water destination. When a target is missing
/// or its device is retired, the feature uses procedural sky reflection.
#[derive(Default, Resource)]
pub struct WaterPlanarReflections(HashMap<Handle<RenderImage2d>, PlanarReflection>);

impl WaterPlanarReflections {
    pub fn publish(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        if output
            .producer()
            .is_none_or(|producer| producer.ticket().epoch != gpu.epoch())
            || !reflection_is_live(&output)
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.0.insert(
            image,
            PlanarReflection {
                device: gpu.device().clone(),
                output,
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, image: Handle<RenderImage2d>) -> Option<WgpuImageOutput> {
        self.0.remove(&image).map(|reflection| reflection.output)
    }
}

fn reflection_is_live(output: &WgpuImageOutput) -> bool {
    output.native_view().is_some()
        && output.producer().is_some_and(|producer| {
            matches!(
                producer.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        })
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterUniform {
    view: ViewUniform,
    inv_view_proj: [[f32; 4]; 4],
    world_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    world_normal_to_view: [[f32; 4]; 3],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    attachment: [f32; 4],
    geometry: [f32; 4],
    phase: [f32; 4],
    shallow: [f32; 4],
    deep: [f32; 4],
    absorption: [f32; 4],
    foam: [f32; 4],
    optical: [f32; 4],
    patch_inv_size: f32,
    ocean_foam_strength: f32,
    caustic_strength: f32,
    wave_mode: u32,
}

struct WaterGrid {
    indices: wgpu::Buffer,
    count: u32,
}

struct WaterGpu {
    pipeline: SurfacePipeline,
    lighting: WorldLighting,
    uniform: Option<wgpu::Buffer>,
    bindings: VecDeque<WaterBindings>,
    sampler: wgpu::Sampler,
    ocean_sampler: wgpu::Sampler,
    grids: HashMap<u32, WaterGrid>,
    ocean_compute: Option<OceanCompute>,
    oceans: HashMap<Entity, OceanMaps>,
}

impl WaterGpu {
    fn new(device: &wgpu::Device) -> Self {
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
        let texture =
            |binding, stage, ty| texture_layout(binding, stage, ty, wgpu::TextureViewDimension::D2);
        let filtered = wgpu::TextureSampleType::Float { filterable: true };
        let lighting = WorldLighting::new(device);
        let pipeline = SurfacePipeline::new(
            device,
            "nara_water3d",
            WATER_3D,
            &[
                wgpu::BindGroupLayoutEntry {
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(size_of::<WaterUniform>() as u64),
                    },
                    ..buffer_layout(0, wgpu::BufferBindingType::Uniform)
                },
                texture(
                    1,
                    fragment,
                    wgpu::TextureSampleType::Float { filterable: false },
                ),
                texture(2, fragment, wgpu::TextureSampleType::Depth),
                texture(3, fragment, filtered),
                sampler_layout(4, fragment, wgpu::SamplerBindingType::Filtering),
                texture(5, both, filtered),
                texture(6, fragment, filtered),
                sampler_layout(7, both, wgpu::SamplerBindingType::Filtering),
            ],
            &lighting.layout,
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_water3d_reflection"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let ocean_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_ocean_repeat"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            lighting,
            uniform: None,
            bindings: VecDeque::new(),
            sampler,
            ocean_sampler,
            grids: HashMap::new(),
            ocean_compute: None,
            oceans: HashMap::new(),
        }
    }

    fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        resolution: u32,
    ) -> Result<&WaterGrid, WgpuRenderError> {
        use std::collections::hash_map::Entry;

        Ok(match self.grids.entry(resolution) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mesh: Vec<_> = (0..resolution)
                    .flat_map(|z| {
                        (0..resolution).flat_map(move |x| grid_cell(x, z, resolution + 1))
                    })
                    .collect();
                entry.insert(WaterGrid {
                    indices: immutable_buffer(
                        gpu,
                        "nara_water3d_indices",
                        wgpu::BufferUsages::INDEX,
                        bytemuck::cast_slice(&mesh),
                    )?,
                    count: mesh.len() as u32,
                })
            }
        })
    }

    fn ocean(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        config: OceanSpectrumConfig,
        time: f32,
    ) -> Result<&OceanMaps, WgpuRenderError> {
        let compute = self
            .ocean_compute
            .get_or_insert_with(|| OceanCompute::new(gpu.device()));
        let maps = self
            .oceans
            .entry(entity)
            .or_insert_with(|| OceanMaps::new(gpu, compute, config.resolution));
        if maps.resolution != config.resolution {
            *maps = OceanMaps::new(gpu, compute, config.resolution);
        }
        if !maps.updated {
            maps.update(gpu, compute, config, time)?;
            maps.updated = true;
        }
        Ok(maps)
    }
}

const OCEAN_LABEL: &str = "nara_ocean_spectrum";

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct OceanUniform {
    resolution: u32,
    seed: u32,
    patch_size: f32,
    wind_speed: f32,
    wind_direction: [f32; 2],
    seconds: f32,
    choppiness: f32,
    amplitude_scale: f32,
    foam_threshold: f32,
    padding: [f32; 2],
}

struct OceanCompute {
    layout: wgpu::BindGroupLayout,
    init: wgpu::ComputePipeline,
    update: [wgpu::ComputePipeline; 4],
}

impl OceanCompute {
    fn new(device: &wgpu::Device) -> Self {
        let buffer = |binding, ty| wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..buffer_layout(binding, ty)
        };
        let storage = wgpu::BufferBindingType::Storage { read_only: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            entries: &[
                buffer(0, wgpu::BufferBindingType::Uniform),
                buffer(1, storage),
                buffer(2, storage),
                storage_image_layout(3),
                storage_image_layout(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, OCEAN_LABEL, FFT_OCEAN_3D);
        let pipeline = |entry| compute_pipeline(device, &shader, Some(&pipeline_layout), entry);
        Self {
            layout,
            init: pipeline("init_h0"),
            update: [
                "evolve_spectrum",
                "ifft_rows",
                "ifft_cols",
                "pack_ocean_maps",
            ]
            .map(pipeline),
        }
    }
}

struct OceanMaps {
    resolution: u32,
    displacement: wgpu::TextureView,
    normal: wgpu::TextureView,
    uniform: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    spectrum: Option<(u32, f32, f32, Vec2)>,
    initialization: GpuInitialization,
    updated: bool,
}

impl OceanMaps {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        resolution: u32,
    ) -> Self {
        let extent = Extent2d {
            width: resolution,
            height: resolution,
        };
        let usage = wgpu::TextureUsages::COPY_DST;
        let displacement = hdr_storage_image(gpu, "nara_ocean_displacement", extent, usage);
        let normal = hdr_storage_image(gpu, "nara_ocean_normal", extent, usage);
        let uniform = uniform_buffer::<OceanUniform>(gpu, OCEAN_LABEL);
        let mut storage = |label, stride| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: u64::from(resolution * resolution) * stride,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            })
        };
        let spectrum = storage("nara_ocean_h0", 16);
        let coefficients = storage("nara_ocean_coefficients", 32);
        let bindings = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(OCEAN_LABEL),
            layout: &compute.layout,
            entries: &[
                uniform_entry::<OceanUniform>(&uniform, 0),
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: spectrum.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: coefficients.as_entire_binding(),
                },
                texture_entry(3, &displacement),
                texture_entry(4, &normal),
            ],
        });
        Self {
            resolution,
            displacement,
            normal,
            uniform,
            bindings,
            spectrum: None,
            initialization: GpuInitialization::default(),
            updated: false,
        }
    }

    fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        config: OceanSpectrumConfig,
        seconds: f32,
    ) -> Result<(), WgpuRenderError> {
        let uniform = OceanUniform {
            resolution: config.resolution,
            seed: config.seed,
            patch_size: config.patch_size,
            wind_speed: config.wind_speed,
            wind_direction: config.wind_direction.to_array(),
            seconds,
            choppiness: config.choppiness,
            amplitude_scale: config.amplitude_scale,
            foam_threshold: config.foam_threshold,
            padding: [0.0; 2],
        };
        copy_uniform(gpu, OCEAN_LABEL, &self.uniform, &uniform)?;
        let spectrum = (
            config.seed,
            config.patch_size,
            config.wind_speed,
            config.wind_direction,
        );
        if self.spectrum != Some(spectrum) {
            self.spectrum = Some(spectrum);
            self.initialization = GpuInitialization::default();
        }
        let tiles = self.resolution.div_ceil(8);
        self.initialization.run(gpu, |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_ocean_init"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&compute.init);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(tiles, tiles, 1);
        });
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(OCEAN_LABEL),
            timestamp_writes: None,
        });
        for (pipeline, (x, y)) in compute.update.iter().zip([
            (tiles, tiles),
            (self.resolution, 1),
            (self.resolution, 1),
            (tiles, tiles),
        ]) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(x, y, 1);
        }
        Ok(())
    }
}

struct WaterBindings {
    textures: [wgpu::TextureView; 5],
    residency: [Option<std::sync::Weak<()>>; 2],
    group: wgpu::BindGroup,
}

struct WaterDraw {
    bindings: wgpu::BindGroup,
    index: wgpu::Buffer,
    count: u32,
    uniform_offset: u32,
}

struct PendingWater {
    entity: Entity,
    resolution: u32,
    uniform: WaterUniform,
    reflection: Option<wgpu::TextureView>,
    spectrum: Option<OceanSpectrumConfig>,
    time: f32,
}

/// Composites water with the opaque scene's color and single-sample reverse-Z depth snapshots.
#[derive(Default)]
pub struct WaterFeature3d {
    extraction: SurfaceExtraction<Water3d>,
    reflections: HashMap<Handle<RenderImage2d>, PlanarReflection>,
    elapsed: f64,
    gpu: Option<WaterGpu>,
    world_id: Option<WorldId>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    pending: Vec<PendingWater>,
    draws: Vec<WaterDraw>,
}

impl RenderFeature3d for WaterFeature3d {
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[nara_render_3d::CLOUD_SHADOW_LABEL]
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction
            .view_layers
            .get(&view.id)
            .is_some_and(|mask| {
                self.extraction.surfaces.iter().any(|surface| {
                    let water = surface.component;
                    mask.intersects(water.render_layers)
                        && water.size.is_finite()
                        && water.size.min_element() > 0.0
                })
            })
    }

    fn needs_shadow_cascades(&self) -> bool {
        true
    }

    fn needs_scene_color(&self) -> bool {
        true
    }
    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.extraction.capture(world, frame);
        self.elapsed = water_elapsed(world, frame);
        if let Some(gpu) = &mut self.gpu {
            if self.world_id == Some(world.id()) {
                gpu.oceans.retain(|&entity, maps| {
                    maps.updated = false;
                    world.get::<Water3d>(entity).is_some()
                });
            } else {
                gpu.oceans.clear();
            }
        }
        self.world_id = Some(world.id());
        self.reflections.clear();
        if let Some(reflections) = world.get_resource::<WaterPlanarReflections>() {
            for surface in &self.extraction.surfaces {
                if let Some(handle) = surface.component.planar_reflection
                    && RenderTarget::Image(handle) != frame.logical_target()
                    && RenderTarget::Image(handle) != frame.target().logical_id()
                    && let Some(reflection) = reflections.0.get(&handle)
                    && reflection_is_live(&reflection.output)
                {
                    self.reflections
                        .entry(handle)
                        .or_insert_with(|| reflection.clone());
                }
            }
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.pipeline = None;
        self.draws.clear();
        self.lighting = None;
        self.pending.clear();
        let Some(&mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let view_uniform = ViewUniform::new(view);
        let world_normal_to_view = padded_mat3(view_normal_matrix(view));
        let vp = view.viewport;
        let viewport = [
            vp.physical_x as f32,
            vp.physical_y as f32,
            vp.physical_width as f32,
            vp.physical_height as f32,
        ];
        let width = view.attachment_extent.width as f32;
        let height = view.attachment_extent.height as f32;
        for surface in &self.extraction.surfaces {
            let water = surface.component;
            if !mask.intersects(water.render_layers)
                || !water.size.is_finite()
                || water.size.min_element() <= 0.0
            {
                continue;
            }
            let reflection = water
                .planar_reflection
                .and_then(|handle| self.reflections.get(&handle))
                .filter(|reflection| &reflection.device == gpu.device())
                .and_then(|reflection| reflection.output.native_view().cloned());
            let resolution = water.subdivisions.clamp(2, 256);
            let wave_speed = finite(water.wave_speed, 1.0).clamp(-1024.0, 1024.0);
            let phase = f64::from(wave_speed) * self.elapsed;
            // Keep FFT dispersion phase `omega * seconds` strictly finite for all resolutions
            // (`max_omega <= 300 rad/s` at patch_size >= 1 m, resolution <= 256 -> `300 * 1e6 << f32::MAX`).
            let time = if phase.is_finite() {
                phase.rem_euclid(1_000_000.0) as f32
            } else {
                0.0
            };
            let waves = Gerstner::new(&water, self.elapsed);
            let reflection_mode = if reflection.is_some() {
                if water.planar_reflection_flip_x {
                    -1.0
                } else {
                    1.0
                }
            } else {
                0.0
            };
            let spectrum = match water.wave_model {
                WaterWaveModel::Gerstner => None,
                WaterWaveModel::FftSpectrum(config) => Some(config.sanitized()),
            };
            let uniform = WaterUniform {
                view: view_uniform,
                inv_view_proj: view.inv_view_proj.to_cols_array_2d(),
                world_from_local: Mat4::from(surface.world_from_local).to_cols_array_2d(),
                normal_from_local: padded_mat3(
                    Mat3::from(surface.local_from_world.matrix3).transpose(),
                ),
                world_normal_to_view,
                viewport,
                scene_bounds: view.scene_color_bounds.to_array(),
                attachment: [width, height, width.recip(), height.recip()],
                geometry: [
                    water.size.x,
                    water.size.y,
                    resolution as f32,
                    waves.amplitude,
                ],
                phase: [
                    waves.phase[0],
                    waves.phase[1],
                    waves.phase[2],
                    waves.frequency,
                ],
                shallow: rgb(water.shallow_color).extend(0.0).to_array(),
                deep: rgb(water.deep_color).extend(0.0).to_array(),
                absorption: water
                    .absorption
                    .map(|value| finite(value, 0.0).max(0.0))
                    .extend(0.0)
                    .to_array(),
                foam: rgb(water.foam_color)
                    .extend(finite(water.foam_depth, 0.35).max(0.0))
                    .to_array(),
                optical: [
                    finite(water.refraction_strength, 0.025).clamp(0.0, 1.0),
                    finite(water.fresnel_f0, 0.02).clamp(0.0, 1.0),
                    finite(water.roughness, 0.16).clamp(0.045, 1.0),
                    reflection_mode,
                ],
                patch_inv_size: spectrum.map_or(0.0, |spectrum| spectrum.patch_size.recip()),
                ocean_foam_strength: spectrum.map_or(0.0, |spectrum| spectrum.foam_strength),
                caustic_strength: spectrum.map_or(0.0, |spectrum| spectrum.caustic_strength),
                wave_mode: u32::from(spectrum.is_some()),
            };
            self.pending.push(PendingWater {
                entity: surface.entity,
                resolution,
                uniform,
                reflection,
                spectrum,
                time,
            });
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        let (Some(color), Some(depth)) = (view.opaque_scene_color, view.opaque_depth) else {
            return Err(WgpuRenderError::InvalidTarget(
                "Water3d requires opaque color and depth snapshots",
            ));
        };
        let state = self.gpu.get_or_insert_with(|| WaterGpu::new(gpu.device()));
        let stride = size_of::<WaterUniform>()
            .next_multiple_of(gpu.device().limits().min_uniform_buffer_offset_alignment as usize);
        let size = stride
            .checked_mul(self.pending.len())
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or(WgpuRenderError::Capacity("water uniforms"))?;
        if u64::from(size) > gpu.device().limits().max_buffer_size {
            return Err(WgpuRenderError::Capacity("water uniforms"));
        }
        if state
            .uniform
            .as_ref()
            .is_none_or(|buffer| buffer.size() < u64::from(size))
        {
            state.uniform = Some(gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_water3d_uniforms"),
                size: u64::from(size),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            state.bindings.clear();
        }
        let uniforms = state.uniform.as_ref().unwrap().clone();
        let mut upload = vec![0; size as usize];
        for (index, draw) in self.pending.iter().enumerate() {
            upload[index * stride..index * stride + size_of::<WaterUniform>()]
                .copy_from_slice(bytemuck::bytes_of(&draw.uniform));
        }
        let source =
            gpu.upload_buffer("nara_water3d_upload", wgpu::BufferUsages::COPY_SRC, &upload)?;
        gpu.encoder()
            .copy_buffer_to_buffer(&source, 0, &uniforms, 0, u64::from(size));
        self.lighting = Some(state.lighting.prepare(gpu, view)?);
        state.bindings.retain(|entry| {
            entry
                .residency
                .iter()
                .flatten()
                .all(|token| token.strong_count() != 0)
        });
        self.pipeline = Some(
            state
                .pipeline
                .pipeline(gpu.device(), "nara_water3d", view.into()),
        );
        for (ordinal, draw) in self.pending.drain(..).enumerate() {
            let grid = state.grid(gpu, draw.resolution)?;
            let index = grid.indices.clone();
            let count = grid.count;
            let (displacement, normal) = if let Some(config) = draw.spectrum {
                let maps = state.ocean(gpu, draw.entity, config, draw.time)?;
                (maps.displacement.clone(), maps.normal.clone())
            } else {
                (color.clone(), color.clone())
            };
            let textures = [
                color.clone(),
                depth.clone(),
                draw.reflection.unwrap_or_else(|| color.clone()),
                displacement,
                normal,
            ];
            let binding = state
                .bindings
                .iter()
                .position(|entry| entry.textures == textures)
                .and_then(|index| state.bindings.remove(index))
                .unwrap_or_else(|| {
                    let entries = [
                        uniform_entry::<WaterUniform>(&uniforms, 0),
                        texture_entry(1, &textures[0]),
                        texture_entry(2, &textures[1]),
                        texture_entry(3, &textures[2]),
                        sampler_entry(4, &state.sampler),
                        texture_entry(5, &textures[3]),
                        texture_entry(6, &textures[4]),
                        sampler_entry(7, &state.ocean_sampler),
                    ];
                    let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("nara_water3d"),
                        layout: &state.pipeline.bindings,
                        entries: &entries,
                    });
                    WaterBindings {
                        textures,
                        residency: [
                            view.opaque_scene_color_residency.clone(),
                            view.opaque_depth_residency.clone(),
                        ],
                        group,
                    }
                });
            let bindings = binding.group.clone();
            if state.bindings.len() == 64 {
                state.bindings.pop_front();
            }
            state.bindings.push_back(binding);
            self.draws.push(WaterDraw {
                bindings,
                index,
                count,
                uniform_offset: (ordinal * stride) as u32,
            });
        }
        Ok(())
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(pipeline) = &self.pipeline {
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..draw.count, 0, 0..1);
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
        self.draws.clear();
        self.pending.clear();
        self.reflections.clear();
        self.gpu = None;
        self.lighting = None;
    }
}

fn view_normal_matrix(view: &RenderFeature3dView<'_>) -> Mat3 {
    if let Some(matrix) = view
        .view
        .mapping_3d()
        .and_then(|mapping| mapping.world_to_view_normal_matrix())
    {
        return matrix;
    }
    let near = view.inv_view_proj.project_point3(Vec3::Z);
    let right = (view.inv_view_proj.project_point3(Vec3::X + Vec3::Z) - near).normalize_or(Vec3::X);
    let up = (view.inv_view_proj.project_point3(Vec3::Y + Vec3::Z) - near).normalize_or(Vec3::Y);
    Mat3::from_cols(right, up, right.cross(up)).transpose()
}

#[cfg(test)]
mod sampling_tests {
    use super::*;

    #[test]
    fn sample_recovers_displaced_coordinates_height_normal_and_velocity() {
        let water = Water3d {
            wave_amplitude: 0.3,
            ..Default::default()
        };
        let t = 0.75;
        let xz = Vec2::new(1.3, -0.75);
        let waves = Gerstner::new(&water, t);
        let (point, dx, dz, _) = waves.evaluate(xz);
        let transform = Affine3A::from_translation(Vec3::new(4.0, 3.0, -2.0));
        let world = transform.transform_point3(point);
        let sample = water
            .sample_transformed_surface(transform, Vec2::new(world.x, world.z), t)
            .unwrap();
        assert!((sample.height - world.y).abs() < 1e-5);
        assert!(sample.normal.abs_diff_eq(dz.cross(dx).normalize(), 1e-5));
        let before = Gerstner::new(&water, t - 0.001).evaluate(xz).0;
        let after = Gerstner::new(&water, t + 0.001).evaluate(xz).0;
        assert!(sample.velocity.abs_diff_eq((after - before) / 0.002, 1e-4));
    }

    #[test]
    fn sample_rejects_singular_flattened_transform_and_keeps_extreme_time_finite() {
        let water = Water3d {
            wave_amplitude: 0.3,
            ..Default::default()
        };
        let flattened = Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0));
        assert!(
            water
                .sample_transformed_surface(flattened, Vec2::ZERO, 1.0)
                .is_none()
        );
        let extreme = water.sample_surface(Vec2::new(2.0, -1.0), f32::MAX);
        assert!(extreme.height.is_finite());
        assert!(extreme.normal.is_finite());
        assert!(extreme.velocity.is_finite());
    }

    #[test]
    fn water_clock_tracks_fixed_time_across_discard_excess_hitches() {
        use std::time::Duration;
        let mut app = nara_app::App::new();
        // Default DiscardExcess drops backlog beyond max_steps_per_frame during a 250ms hitch.
        app.update_with_delta(Duration::from_millis(250)).unwrap();
        let world = app.world();
        let real = *world.resource::<nara_app::RealTime>();
        let fixed = *world.resource::<nara_app::FixedTime>();
        let render = *world.resource::<nara_app::RenderTime>();
        let virtual_time = *world.resource::<nara_app::VirtualTime>();
        let settings = *world.resource::<nara_app::RuntimeTimeSettings>();
        assert!(
            virtual_time.elapsed > fixed.elapsed() + Duration::from_millis(100),
            "expected DiscardExcess hitch gap between virtual and fixed clocks"
        );
        let expected = fixed.elapsed().as_secs_f64() + render.remainder().as_secs_f64();
        let captured =
            nara_render_core::CapturedRenderTime::new(real, virtual_time, render, settings);
        let actual_captured = crate::gpu::water_elapsed_from_time(world, Some(captured));
        let actual_world = crate::gpu::water_elapsed_from_time(world, None);
        assert!(
            (actual_captured - expected).abs() < 1e-9,
            "{actual_captured} vs {expected}"
        );
        assert!(
            (actual_world - expected).abs() < 1e-9,
            "{actual_world} vs {expected}"
        );
    }
}
