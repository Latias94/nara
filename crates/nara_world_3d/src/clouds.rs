use crate::gpu::volume_noise::WorldVolumeNoise;
use nara_render_3d::{
    EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind, EffectPsoRecipeKey3d, EffectPsoView3d,
    PsoPrewarmOutcome,
};
use nara_render_core::gpu::GpuAllocationId;
use std::collections::HashMap;

use crate::shader::builtin::{
    CLOUDS_3D, CLOUDS_3D_PROJECT_SHADOW_WORKGROUP_SIZE,
    CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE, dispatch,
};
use bytemuck::{Pod, Zeroable};
use nara_core::{Vec2, Vec3};
use nara_ecs::{EntityRef, QueryState, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    DirectionalLight, ProjectedLightMask, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dView, WindField3d,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{PooledTextureDescriptor, ViewHistory, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::DayNightSample;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, WorldOriginOffset3d};
use nara_scene::{WindPhase3d, WorldWind3d};

use crate::gpu::{
    ComponentQuery, GpuInitialization, VolumeAtmospheres, VolumeInputs, VolumePass,
    VolumePipelines, VolumeStage, VolumeView, VolumeWind, bounded_celestial_radiance,
    camera_position, copy_uniform, repeat_linear_sampler, rgb, sampler_entry, sampler_layout,
    shader_module, single_group_compute, texture_entry, texture_layout, uniform_entry,
    virtual_elapsed, volume_extent, volume_texture, volume_wind,
};
mod authored;
#[cfg(test)]
#[path = "../tests/unit/clouds.rs"]
mod tests;
use authored::{AuthoredClouds, CloudIdentity, HeroUniform, MAX_HEROES, Weather};

/// A world-wide cloud layer. The enabled layer with the lowest entity index is used.
pub use nara_render_data_3d::VolumetricClouds3d;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CloudUniform {
    view: VolumeView,
    sun_direction: [f32; 4],
    sun_radiance: [f32; 4],
    moon_direction: [f32; 4],
    moon_radiance: [f32; 4],
    ambient: [f32; 4],
    wind: VolumeWind,
    layer: [f32; 4],
    noise: [f32; 4],
    weather: [f32; 4],
    shape: [f32; 4],
    shadow: [f32; 4],
    steps: [u32; 4],
    authored_weather: [f32; 4],
    hero_noise_phase: [f32; 4],
    heroes: [HeroUniform; MAX_HEROES],
    tiles: [[u32; 4]; 32],
    hero_min: [f32; 4],
    hero_max: [f32; 4],
}

const CLOUD_LABEL: &str = "nara_volumetric_clouds";
const CLOUD_HISTORY: [&str; 2] = [
    "nara.world3d.clouds.history",
    "nara.world3d.clouds.geometry",
];
const NOISE_LABEL: &str = "nara_clouds_noise";
const WEATHER_SIZE: u32 = 128;
const SHADOW_SIZE: u32 = 256;
const SHADOW_EXTENT: Extent2d = Extent2d {
    width: SHADOW_SIZE,
    height: SHADOW_SIZE,
};

// Conservative projected AABBs on a 16 x 8 grid. A box crossing the eye plane
// covers every tile. Pad for rounding to the scene-depth pixel used by volume_ray.
fn hero_tiles(
    heroes: &[HeroUniform],

    clip: nara_core::Mat4,
    width: u32,
    height: u32,
) -> [[u32; 4]; 32] {
    let mut tiles = [[0; 4]; 32];
    let padding = Vec2::new(1.0 / width as f32, 1.0 / height as f32);
    for (index, hero) in heroes.iter().enumerate() {
        let center = Vec3::from_slice(&hero.center_density);
        let radii = Vec3::from_slice(&hero.radii_billow);
        let mut lo = Vec2::splat(f32::INFINITY);
        let mut hi = -lo;
        for corner in 0..8 {
            let sign = |bit| if corner & bit == 0 { -1. } else { 1. };
            let point = center + radii * Vec3::new(sign(1), sign(2), sign(4));
            let projected = clip * point.extend(1.);
            if projected.w <= 1e-5 {
                lo = Vec2::ZERO;
                hi = Vec2::ONE;
                break;
            }
            let uv = projected.truncate().truncate() / projected.w * Vec2::new(0.5, -0.5) + 0.5;
            lo = lo.min(uv);
            hi = hi.max(uv);
        }
        let grid = Vec2::new(16., 8.);
        let first = ((lo - padding).clamp(Vec2::ZERO, Vec2::ONE) * grid).as_uvec2();
        let end = ((hi + padding).clamp(Vec2::ZERO, Vec2::ONE) * grid)
            .ceil()
            .as_uvec2();
        for y in first.y..end.y {
            for x in first.x..end.x {
                tiles[(y * 4 + x / 4) as usize][(x % 4) as usize] |= 1 << index;
            }
        }
    }
    tiles
}

impl CloudUniform {
    fn new(
        clouds: VolumetricClouds3d,
        elapsed: f64,
        view: &RenderFeature3dView<'_>,
        atmosphere: Option<&DayNightSample>,
        (wind, light_mask): ((WorldWind3d, WindPhase3d), Option<ProjectedLightMask>),
        authored: &AuthoredClouds,
    ) -> Self {
        let origin = VolumeView::origin(view);
        let height = crate::gpu::effective_temporal(view)
            .world_position_f64(origin)
            .y;
        let altitude = height as f32;
        let lighting = view.lighting;
        let sky_irradiance = (lighting.ambient_color * 0.45
            + lighting.sky_zenith.lerp(lighting.sky_horizon, 0.20))
        .to_vec3();
        let direct = lighting.sun_radiance.to_vec3();
        let direction = -lighting.sun_direction;
        let (sun_direction, sun_radiance, moon_direction, moon_radiance) =
            atmosphere.map_or((direction, direct, Vec3::ZERO, Vec3::ZERO), |sky| {
                let mut sun = rgb(sky.sun_color) * sky.sun_intensity;
                let mut moon = rgb(sky.moon_color) * sky.moon_intensity;
                if direct.max_element() > 0.0 {
                    // Respect the active light's radiance up to the sky's local illumination.
                    if direction.dot(sky.sun_direction) >= direction.dot(sky.moon_direction) {
                        sun = bounded_celestial_radiance(sun, direct);
                    } else {
                        moon = bounded_celestial_radiance(moon, direct);
                    }
                }
                (sky.sun_direction, sun, sky.moon_direction, moon)
            });
        let tangent = |height: f32| (height * (2.0 * clouds.planet_radius + height)).sqrt();
        let top = (clouds.base_altitude + clouds.layer_thickness).max(0.0);
        let distance = (1.25 * (tangent(altitude.max(0.0)) + tangent(top))).max(20_000.0);
        // A small isotropic term approximates light scattered back into the layer.
        let ambient = sky_irradiance + 0.05 * (sun_radiance + moon_radiance);
        let phase = |view, frequency| {
            VolumeView::advected_phase(
                view,
                &wind.1,
                (clouds.wind_velocity, elapsed),
                clouds.use_world_wind,
                f64::from(frequency),
                1.0,
            )
        };
        let noise = phase(Some(view), clouds.cloud_scale);
        let weather = phase(Some(view), clouds.weather_scale);
        let hero_phase = phase(None, clouds.cloud_scale);
        let mut shadow = [0.0; 4];
        if let Some(projection) = light_mask {
            let corner = projection.origin_xz - Vec2::new(origin.x, origin.z);
            shadow = [corner.x, corner.y, projection.inv_extent.recip(), 0.0];
        }
        let (heroes, count) = authored.uniforms(view.view.id, origin);
        let active = &heroes[..count as usize];
        let mut hero_min = Vec3::splat(f32::MAX);
        let mut hero_max = Vec3::splat(f32::MIN);
        for hero in active {
            let center = Vec3::from_slice(&hero.center_density);
            let radii = Vec3::from_slice(&hero.radii_billow);
            hero_min = hero_min.min(center - radii);
            hero_max = hero_max.max(center + radii);
        }
        let authored_weather = authored.weather.as_ref().map_or([0.0; 4], |weather| {
            shadow[3] = weather.blend();
            weather.uniform(view)
        });
        Self {
            view: VolumeView::new(
                view,
                volume_extent(view.view, clouds.resolution_scale),
                distance,
                clouds.temporal_blend,
            ),
            sun_direction: sun_direction.extend(0.0).to_array(),
            sun_radiance: sun_radiance.extend(0.0).to_array(),
            moon_direction: moon_direction.extend(0.0).to_array(),
            moon_radiance: moon_radiance.extend(0.0).to_array(),
            ambient: (rgb(clouds.ambient_tint) * ambient).extend(0.0).to_array(),
            wind: if clouds.use_world_wind {
                VolumeWind::new(view, wind)
            } else {
                VolumeWind::CALM
            },
            layer: [
                (f64::from(clouds.base_altitude) - height) as f32,
                clouds.layer_thickness,
                clouds.coverage,
                clouds.density,
            ],
            noise: [noise.x, noise.y, clouds.cloud_scale, clouds.detail_erosion],
            weather: [
                weather.x,
                weather.y,
                clouds.weather_scale,
                clouds.weather_contrast,
            ],
            shape: [
                (f64::from(clouds.planet_radius) + height) as f32,
                clouds.anvil_bias,
                clouds.forward_scattering,
                clouds.silver_lining,
            ],
            shadow,
            steps: [
                clouds.ray_steps,
                clouds.light_steps,
                altitude.to_bits(),
                count,
            ],
            authored_weather,
            hero_noise_phase: [hero_phase.x, hero_phase.y, 0.0, 0.0],
            heroes,
            hero_min: hero_min.extend(0.).to_array(),
            hero_max: hero_max.extend(0.).to_array(),
            tiles: hero_tiles(
                active,
                view.raster_relative_world_to_clip,
                view.viewport.physical_width,
                view.viewport.physical_height,
            ),
        }
    }
}

struct ShadowBindings {
    image: wgpu::TextureView,
    residency: GpuAllocationId,
    wind_noise: wgpu::TextureView,
    wind_residency: GpuAllocationId,
    group: wgpu::BindGroup,
}

const OWNER: EffectPsoOwnerId = EffectPsoOwnerId("nara.world.clouds");
const SHADOW: u64 = 0;
const RAYMARCH: u64 = 1;
const RESOLVE: u64 = 2;
const COMPOSITE: u64 = 3;

struct CloudPipelines {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    shadow: Option<wgpu::ComputePipeline>,
    volume: Option<VolumePipelines>,
}
impl CloudPipelines {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            shader: shader_module(device, CLOUD_LABEL, CLOUDS_3D()),
            shadow: None,
            volume: None,
        }
    }
    fn volume(&mut self, cache: Option<&wgpu::PipelineCache>) -> &mut VolumePipelines {
        self.volume.get_or_insert_with(|| {
            VolumePipelines::new(
                &self.device,
                cache,
                CLOUD_LABEL,
                self.shader.clone(),
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                true,
                &raymarch_inputs(),
            )
        })
    }
    fn shadow(&mut self, cache: Option<&wgpu::PipelineCache>) -> &wgpu::ComputePipeline {
        self.shadow.get_or_insert_with(|| {
            single_group_compute(
                &self.device,
                cache,
                &self.shader,
                "project_shadow",
                &shadow_entries(),
            )
        })
    }
}

struct CloudGpu {
    pass: VolumePass,
    noise: wgpu::TextureView,
    weather: wgpu::TextureView,
    weather_override: Option<(
        wgpu::TextureView,
        nara_render_core::gpu::GpuAllocationId,
        nara_render_core::gpu::PhysicalImageRevision,
    )>,
    sampler: wgpu::Sampler,
    generate: wgpu::ComputePipeline,
    weather_bindings: wgpu::BindGroup,
    initialization: GpuInitialization,
    shadow_bindings: Vec<ShadowBindings>,
}

pub(crate) fn raymarch_inputs() -> [wgpu::BindGroupLayoutEntry; 4] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        texture_layout(
            4,
            compute,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D3,
        ),
        sampler_layout(5, compute, wgpu::SamplerBindingType::Filtering),
        texture_layout(
            14,
            compute,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
        texture_layout(
            11,
            compute,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
    ]
}

#[test]
fn cloud_auxiliary_layouts() {
    use nara_render_core::gpu::PipelineTarget::Compute;
    nara_render_core::gpu::adapter_matrix::check(
        Compute,
        &[&shadow_entries()],
        (0, 1),
        "Restricted-1",
    );
    for i in 0..2 {
        nara_render_core::gpu::adapter_matrix::check(
            Compute,
            &[&[crate::gpu::volume_noise::noise_entry(i)]],
            (0, 1),
            "Restricted-1",
        );
    }
}

fn shadow_entries() -> [wgpu::BindGroupLayoutEntry; 7] {
    let [noise, sampler, procedural, weather] = raymarch_inputs();
    [
        crate::gpu::buffer_layout(
            0,
            wgpu::ShaderStages::COMPUTE,
            wgpu::BufferBindingType::Uniform,
        ),
        noise,
        sampler,
        crate::gpu::storage_image_layout(10),
        weather,
        wgpu::BindGroupLayoutEntry {
            binding: 12,
            ..weather
        },
        procedural,
    ]
}

fn admit_cloud(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    stage: Option<VolumeStage>,
) -> Result<(), WgpuRenderError> {
    match stage {
        Some(stage) => VolumePipelines::admit(device, true, &raymarch_inputs(), stage, WORKGROUPS),
        None => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "project_shadow",
            &[&shadow_entries()],
            crate::shader::builtin::CLOUDS_3D_PROJECT_SHADOW_WORKGROUP_SIZE,
            0,
        ),
    }
}

fn admit_cloud_pass(gpu: &RenderFeature3dPrepare<'_, '_>) -> Result<(), WgpuRenderError> {
    for stage in [VolumeStage::Raymarch, VolumeStage::Resolve] {
        admit_cloud(gpu.gpu_context().into(), Some(stage))?;
    }
    nara_render_core::gpu::PipelineTarget::admit_compute(
        gpu.gpu_context(),
        "generate_weather",
        &[&[crate::gpu::volume_noise::noise_entry(1)]],
        crate::shader::builtin::CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE,
        0,
    )
}

impl CloudGpu {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        shared: &WorldVolumeNoise,
        noise: wgpu::TextureView,
        pipelines: &mut CloudPipelines,
    ) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let weather = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_cloud_weather"),
                size: wgpu::Extent3d {
                    width: WEATHER_SIZE,
                    height: WEATHER_SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let pipeline_cache = gpu.pipeline_cache();
        let generate = shared.weather_pipeline(gpu)?;
        let weather_bindings = nara_render_core::gpu::GpuContext::create_bind_group(
            device,
            &wgpu::BindGroupDescriptor {
                label: Some(NOISE_LABEL),
                layout: &generate.get_bind_group_layout(0),
                entries: &[texture_entry(1, &weather)],
            },
        );
        let sampler = repeat_linear_sampler(device, NOISE_LABEL);
        pipelines.volume(pipeline_cache);
        let pass = VolumePass::new::<CloudUniform>(
            gpu,
            CLOUD_LABEL,
            pipelines.volume.take().unwrap(),
            true,
            (CLOUD_HISTORY, WORKGROUPS),
        );
        Ok(Self {
            pass,
            noise,
            weather,
            weather_override: None,
            sampler,
            generate,
            weather_bindings,
            initialization: GpuInitialization::default(),
            shadow_bindings: Vec::new(),
        })
    }

    fn select_weather(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        authored: Option<&Weather>,
    ) -> Result<(), WgpuRenderError> {
        let next = authored
            .map(|weather| {
                gpu.submit_mip_demand(nara_render_core::gpu::ImageMipDemand::new(
                    weather.image.content_hash(),
                    0,
                    WEATHER_SIZE,
                ));
                gpu.sampled_image_with_residency(&weather.image)
            })
            .transpose()?;
        if next != self.weather_override {
            // VolumePass's shared key covers depth and history. Evict when its weather input changes.
            self.pass.prune_bindings(false);
            self.shadow_bindings.clear();
            self.weather_override = next;
        }
        Ok(())
    }

    fn generate_weather(&self, gpu: &mut RenderFeature3dPrepare<'_, '_>) {
        self.initialization.run(gpu, |gpu| {
            gpu.insert_debug_marker("world.clouds.weather");
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(NOISE_LABEL),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.generate);
            pass.set_bind_group(0, &self.weather_bindings, &[]);
            let [x, y, z] = dispatch::dispatch_workgroups_2d(
                [WEATHER_SIZE; 2],
                CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE,
            );
            pass.dispatch_workgroups(x, y, z);
        });
    }

    fn project_shadow(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        shadow: &wgpu::ComputePipeline,
        image: &wgpu::TextureView,
        residency: GpuAllocationId,
        wind: &WindField3d,
        uniform: &CloudUniform,
    ) -> Result<(), WgpuRenderError> {
        self.generate_weather(gpu);
        self.shadow_bindings
            .retain(|entry| entry.residency.is_live() && entry.wind_residency.is_live());
        let cached = self.shadow_bindings.iter().position(|entry| {
            entry.image == *image
                && entry.residency == residency
                && entry.wind_noise == wind.noise
                && entry.wind_residency == wind.noise_residency
        });
        let bindings = if let Some(index) = cached {
            self.shadow_bindings.remove(index)
        } else {
            let [weather, procedural] = authored::weather_bindings(
                self.weather_override.as_ref().map(|v| &v.0),
                &self.weather,
            );
            let group = nara_render_core::gpu::GpuContext::create_bind_group(
                gpu.device(),
                &wgpu::BindGroupDescriptor {
                    label: Some(crate::CLOUD_LIGHT_MASK.name),
                    layout: &shadow.get_bind_group_layout(0),
                    entries: &[
                        uniform_entry::<CloudUniform>(self.pass.uniform(), 0),
                        texture_entry(4, &self.noise),
                        sampler_entry(5, &self.sampler),
                        texture_entry(10, image),
                        weather,
                        texture_entry(12, &wind.noise),
                        procedural,
                    ],
                },
            );
            ShadowBindings {
                image: image.clone(),
                residency,
                wind_noise: wind.noise.clone(),
                wind_residency: wind.noise_residency,
                group,
            }
        };
        copy_uniform(
            gpu,
            crate::CLOUD_LIGHT_MASK.name,
            self.pass.uniform(),
            uniform,
        )?;
        gpu.insert_debug_marker("world.clouds.project_shadow");
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(crate::CLOUD_LIGHT_MASK.name),
            timestamp_writes: None,
        });
        pass.set_pipeline(shadow);
        pass.set_bind_group(0, &bindings.group, &[]);
        let [x, y, z] = dispatch::dispatch_workgroups_2d(
            [SHADOW_SIZE; 2],
            CLOUDS_3D_PROJECT_SHADOW_WORKGROUP_SIZE,
        );
        pass.dispatch_workgroups(x, y, z);
        if self.shadow_bindings.len() == 8 {
            self.shadow_bindings.remove(0);
        }
        self.shadow_bindings.push(bindings);
        Ok(())
    }
}

type DirectionalQuery = (
    EntityRef<'static>,
    &'static DirectionalLight,
    &'static GlobalTransform,
);

/// Captures the cloud shadow producer before the graph plans its shared texture receivers.
#[derive(Default)]
struct CloudShadowProjections {
    query: Option<(WorldId, QueryState<DirectionalQuery>)>,
    views: HashMap<RenderViewId, ProjectedLightMask>,
}

impl CloudShadowProjections {
    fn capture(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        origin: WorldOriginOffset3d,
        clouds: Option<VolumetricClouds3d>,
    ) {
        self.views.clear();
        let Some(clouds) = clouds.filter(|clouds| clouds.shadow_strength > 0.0) else {
            return;
        };
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        for view in frames.iter().flat_map(|frame| frame.views()) {
            if world
                .get::<crate::PlanarReflectionGuard>(view.camera_entity)
                .is_some()
            {
                continue;
            }
            let Some(eye) = camera_position(world, view) else {
                continue;
            };
            let mask = nara_render_3d::ViewVisibility::capture(world, view);
            let direction = self
                .query
                .as_ref()
                .into_iter()
                .flat_map(|(_, query)| query.iter_manual(world))
                .filter_map(|(entity, light, transform)| {
                    if entity
                        .get::<InheritedVisibility>()
                        .is_some_and(|visibility| !visibility.get())
                        || !mask.sees(
                            entity.id(),
                            entity.get::<RenderLayers>().copied().unwrap_or_default(),
                        )
                        || !light.intensity.is_finite()
                        || light.intensity <= 0.0
                    {
                        return None;
                    }
                    let radiance = Vec3::new(light.color.r, light.color.g, light.color.b)
                        .max(Vec3::ZERO)
                        * light.intensity;
                    if !radiance.is_finite() || radiance.max_element() <= 0.0 {
                        return None;
                    }
                    let direction = world
                        .get_resource::<nara_render_data::CameraPresentationPoses>()
                        .map_or_else(
                            || transform.affine(),
                            |poses| poses.resolve(entity.id(), transform),
                        )
                        .transform_vector3(Vec3::NEG_Z)
                        .try_normalize()?;
                    // Match CSM selection. If no light requests CSM, project the dominant light.
                    Some(((!light.shadows_enabled, entity.id().to_bits()), direction))
                })
                .min_by_key(|(key, _)| *key)
                .map_or(Vec3::ZERO, |(_, direction)| direction);
            let origin = crate::gpu::camera_origin(world, view, origin);
            let [x, _, z] = origin.local_to_world_f64(eye);
            let [offset_x, _, offset_z] = origin.accumulated_offset;
            let texel = f64::from(clouds.shadow_extent) / f64::from(SHADOW_SIZE);
            let corner = |coordinate: f64, offset| {
                ((coordinate / texel).round() * texel
                    - offset
                    - f64::from(clouds.shadow_extent) * 0.5) as f32
            };
            self.views.insert(
                view.id,
                ProjectedLightMask {
                    texture: crate::CLOUD_LIGHT_MASK,
                    origin_xz: Vec2::new(corner(x, offset_x), corner(z, offset_z)),
                    inv_extent: clouds.shadow_extent.recip(),
                    strength: clouds.shadow_strength,
                    // ProjectedLightMask and stock PBR lights both encode direction of travel.
                    light_direction: direction,
                },
            );
        }
    }
}

struct CloudSample {
    identity: CloudIdentity,
    advection: [f64; 2],
}

impl CloudSample {
    fn displacement_since(&self, previous: &Self) -> Option<Vec2> {
        let offset = Vec2::new(
            (self.advection[0] - previous.advection[0]) as f32,
            (self.advection[1] - previous.advection[1]) as f32,
        );
        (self.identity == previous.identity && offset.is_finite()).then_some(offset)
    }
}

/// Raymarches and composites [`VolumetricClouds3d`] after transparent draws.
#[derive(Default)]
pub struct VolumetricCloudsFeature3d {
    compute_unavailable: bool,
    query: ComponentQuery<VolumetricClouds3d>,
    config: Option<VolumetricClouds3d>,
    authored: AuthoredClouds,
    atmospheres: VolumeAtmospheres,
    shadows: CloudShadowProjections,
    history: ViewHistory<CloudSample>,
    // The retirement callback distinguishes replaced presentations of the same image.
    presentations: HashMap<RenderViewId, (RenderTarget, RenderPresentationStamp)>,
    reflections: std::collections::HashSet<RenderViewId>,
    world: Option<WorldId>,
    origin: WorldOriginOffset3d,
    elapsed: f64,
    shared: WorldVolumeNoise,
    gpu: Option<CloudGpu>,
    pipelines: Option<CloudPipelines>,
}

impl VolumetricCloudsFeature3d {
    fn recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>, shadow: bool) {
        if self.compute_unavailable {
            return;
        }
        self.shared.collect(out, true);
        let fixed = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: None,
            sample_count: 1,
        };
        for variant in [SHADOW, RAYMARCH, RESOLVE, COMPOSITE] {
            if (variant == SHADOW && !shadow)
                || (variant == COMPOSITE && view.depth_format.is_none())
            {
                continue;
            }
            let (pass, view) = if variant == COMPOSITE {
                (EffectPsoPassKind::AfterTransparent, *view)
            } else {
                (EffectPsoPassKind::Compute, fixed)
            };
            let key = EffectPsoRecipeKey3d {
                owner: OWNER,
                pass,
                variant,
                view,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    fn config_for(
        world: &World,
        query: &mut ComponentQuery<VolumetricClouds3d>,
        authored: &AuthoredClouds,
    ) -> Option<VolumetricClouds3d> {
        query
            .first_enabled(world, |_, clouds| clouds.enabled)
            .map(|(_, settings)| settings.sanitized())
            .map(|mut clouds| {
                if clouds.coverage == 0.0 && authored.weather.is_none() {
                    clouds.density = 0.0;
                }
                clouds
            })
            .or_else(|| {
                authored.has_candidates().then(|| VolumetricClouds3d {
                    coverage: 0.0,
                    density: 0.0,
                    ..Default::default()
                })
            })
    }
    pub(crate) fn with_noise(shared: WorldVolumeNoise) -> Self {
        Self {
            shared,
            ..Default::default()
        }
    }

    /// Returns the number of eligible hero clouds omitted from the view's eight GPU slots.
    #[must_use]
    pub fn hero_cloud_overflow(&self, view: RenderViewId) -> usize {
        self.authored.overflow(view)
    }
}

impl RenderFeature3d for VolumetricCloudsFeature3d {
    fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        if self.config.is_some() {
            self.recipes(view, out, !self.shadows.views.is_empty());
        }
    }
    fn prewarm_pso(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        use PsoPrewarmOutcome::*;
        if key.owner != OWNER {
            return self.shared.prewarm(ctx, key);
        }
        let stage = match (key.pass, key.variant) {
            (EffectPsoPassKind::Compute, SHADOW) => None,
            (EffectPsoPassKind::Compute, RAYMARCH) => Some(VolumeStage::Raymarch),
            (EffectPsoPassKind::Compute, RESOLVE) => Some(VolumeStage::Resolve),
            (EffectPsoPassKind::AfterTransparent, COMPOSITE) => {
                let Some(target) = crate::gpu::PipelineKey::effect(key.view) else {
                    return Unsupported;
                };
                Some(VolumeStage::Composite(target))
            }
            _ => return Unsupported,
        };
        if self
            .pipelines
            .as_ref()
            .is_some_and(|p| p.device != *ctx.device)
        {
            self.clear_caches();
        }
        let resident = match &stage {
            None => self.pipelines.as_ref().is_some_and(|p| p.shadow.is_some()),
            Some(stage) => {
                if let Some(gpu) = &mut self.gpu {
                    match stage {
                        VolumeStage::Composite(k) => gpu.pass.composite().resident(*k),
                        _ => true,
                    }
                } else {
                    self.pipelines
                        .as_ref()
                        .and_then(|p| p.volume.as_ref())
                        .is_some_and(|p| p.resident(stage))
                }
            }
        };
        if resident {
            return Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return Pending;
        }
        if admit_cloud(ctx.device.into(), stage).is_err() {
            return Unsupported;
        }
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| CloudPipelines::new(ctx.device));
        match stage {
            None => {
                pipelines.shadow(ctx.pipeline_cache);
            }
            Some(VolumeStage::Composite(k)) if self.gpu.is_some() => {
                self.gpu
                    .as_mut()
                    .unwrap()
                    .pass
                    .composite()
                    .pipeline(ctx.device, CLOUD_LABEL, k);
            }
            Some(stage) => {
                pipelines
                    .volume(ctx.pipeline_cache)
                    .ensure(ctx.device, ctx.pipeline_cache, stage)
            }
        }
        Resident { cache_hit: false }
    }
    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        OWNER.shader_fingerprint(&[CLOUDS_3D(), crate::shader::builtin::CLOUDS_NOISE_3D()])
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !VolumePass::supported(capabilities);
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::OPAQUE_DEPTH,
            shared_writes: &[nara_render_3d::FeatureTextureWrite {
                key: crate::CLOUD_LIGHT_MASK,
                hook: nara_render_3d::FeatureHook::Compute,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if self.world.replace(world.id()) != Some(world.id()) {
            self.history = ViewHistory::default();
            self.presentations.clear();
        }
        let retained = |target| {
            world
                .get_resource::<nara_render_core::RenderImageTargets>()
                .is_some_and(|targets| targets.is_retained_target(target))
        };
        self.history.stage_retirements_retaining(
            |camera| world.get_entity(camera).is_ok(),
            frames,
            complete,
            retained,
        );
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        if submitted {
            self.history.finish_retirements(true);
            self.presentations
                .retain(|id, _| self.history.submitted(*id).is_some());
        } else {
            self.history.abort();
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if submitted
            && frame
                .image_registration()
                .is_some_and(|image| !image.is_live())
        {
            self.history.retire_target(frame.temporal_target(), None);
        } else {
            self.history.finish(frame, submitted);
        }
        if submitted {
            let target = frame.temporal_target();
            self.presentations
                .retain(|_, (previous, _)| *previous != target);
            for view in frame.views() {
                if self.history.submitted(view.id).is_some() {
                    self.presentations
                        .insert(view.id, (target, frame.presentation_stamp()));
                }
            }
        }
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        let targets: std::collections::HashSet<_> = self
            .presentations
            .values()
            .filter_map(|&(target, stamp)| retired(target, stamp).then_some(target))
            .collect();
        self.history
            .retire_matching(|target| targets.contains(&target));
        self.presentations
            .retain(|_, (target, _)| !targets.contains(target));
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        !self.reflections.contains(&view.id)
            && self.config.is_some_and(|clouds| {
                clouds.density > 0.0 || self.authored.has_view_heroes(view.id)
            })
    }

    fn scratch_texture(
        &self,
        view: &ExtractedView,
    ) -> Option<nara_render_core::gpu::PooledTextureDescriptor> {
        if !self.is_active_for_view(view) {
            return None;
        }
        let compact =
            crate::gpu::compact_extent(volume_extent(view, self.config?.resolution_scale));
        // Stack fresh color and geometry in a single graph-owned scratch lease.
        Some(crate::gpu::volume_descriptor(Extent2d {
            height: compact.height * 2,
            ..compact
        }))
    }

    fn declare_history(
        &self,
        view: &ExtractedView,
        graph: &mut nara_render_core::gpu::ViewGraph<'_>,
    ) {
        if let Some(config) = self.config.filter(|_| self.is_active_for_view(view)) {
            let descriptor = volume_texture(view, config.resolution_scale);
            graph.history_textures(CLOUD_HISTORY.map(|slot| (slot, descriptor)), true);
        }
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: nara_render_core::gpu::GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        if self.is_active_for_view(view)
            && self
                .config
                .is_some_and(|clouds| clouds.shadow_strength > 0.0)
        {
            Some(PooledTextureDescriptor {
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(SHADOW_EXTENT, wgpu::TextureFormat::Rgba16Float)
            })
        } else {
            None
        }
    }

    fn publish_view_metadata(
        &self,
        view: &ExtractedView,
        metadata: &mut nara_render_3d::ViewMetadata,
    ) {
        if self.is_active_for_view(view)
            && let Some(&projection) = self.shadows.views.get(&view.id)
        {
            metadata.insert(projection);
        }
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let wind_field = board.get::<WindField3d>().expect("view wind field");
        let light_mask = board.get::<ProjectedLightMask>().copied();
        if let Some(clouds) = self.config.filter(|_| light_mask.is_some()) {
            let (image, residency) = board.write(crate::CLOUD_LIGHT_MASK)?;
            let mut uniform = CloudUniform::new(
                clouds,
                self.elapsed,
                view,
                None,
                (volume_wind(wind_field), light_mask),
                &self.authored,
            );
            if let Some(projection) = board.get::<nara_render_3d::ProjectedLightMask>().copied() {
                // The raymarch travels from the receiver toward the selected emitter.
                uniform.sun_direction = (-projection.light_direction).extend(0.0).to_array();
            }
            let pipelines = self
                .pipelines
                .get_or_insert_with(|| CloudPipelines::new(gpu.device()));
            if self.gpu.is_none() {
                admit_cloud_pass(gpu)?;
            }
            if pipelines.shadow.is_none() {
                admit_cloud(gpu.gpu_context().into(), None)?;
            }
            let noise = self.shared.read(gpu)?;
            if self.gpu.is_none() {
                self.gpu = Some(CloudGpu::new(gpu, &self.shared, noise, pipelines)?);
            }
            let state = self.gpu.as_mut().unwrap();
            state.select_weather(gpu, self.authored.weather.as_ref())?;
            state.project_shadow(
                gpu,
                pipelines.shadow(gpu.pipeline_cache()),
                image,
                residency,
                wind_field,
                &uniform,
            )?;
        }
        Ok(())
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.config = None;
            self.shadows.views.clear();
            return;
        }
        self.reflections.clear();
        self.reflections.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter_map(|view| {
                    world
                        .get::<crate::PlanarReflectionGuard>(view.camera_entity)
                        .map(|_| view.id)
                }),
        );
        self.authored.extract(world);
        self.origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.config = Self::config_for(world, &mut self.query, &self.authored);
        self.shadows
            .capture(world, frames, self.origin, self.config);
        self.authored
            .select_views(world, frames, self.origin, &self.shadows.views);
        self.config = self
            .config
            .filter(|clouds| clouds.density > 0.0 || self.authored.has_heroes());
        self.atmospheres
            .capture(world, frames, |_| self.config.is_some());
        if self.config.is_some() {
            self.elapsed = virtual_elapsed(world, frames);
        }
        if let Some(state) = &mut self.gpu {
            state.pass.prune_bindings(self.config.is_some());
            if self.config.is_none() {
                state.weather_override = None;
            }
            if self
                .config
                .is_none_or(|clouds| clouds.shadow_strength == 0.0)
            {
                state.shadow_bindings.clear();
            }
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let wind_field = board.get::<WindField3d>().expect("view wind field");
        let light_mask = board.get::<ProjectedLightMask>().copied();
        if let Some(state) = &mut self.gpu {
            state.pass.clear_draw();
        }
        let (Some(clouds), Some(depth)) = (self.config, view.opaque_depth) else {
            return Ok(());
        };
        let frame = gpu.frame_packet();
        let mut advection = clouds.wind_velocity.as_dvec2() * self.elapsed;
        if clouds.use_world_wind {
            advection += volume_wind(wind_field).1.advection();
        }
        let sample = CloudSample {
            identity: self.authored.identity(
                view.view.id,
                WorldOriginOffset3d {
                    accumulated_offset: crate::gpu::effective_temporal(view).world_origin_offset,
                    ..self.origin
                },
            ),
            advection: advection.to_array(),
        };
        let offset = self
            .history
            .previous(frame, view.view, view.temporal)
            .and_then(|previous| sample.displacement_since(previous));
        let extent = volume_extent(view.view, clouds.resolution_scale);
        let mut uniform = CloudUniform::new(
            clouds,
            self.elapsed,
            view,
            self.atmospheres.get(view),
            (volume_wind(wind_field), light_mask),
            &self.authored,
        );
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| CloudPipelines::new(gpu.device()));
        if self.gpu.is_none() {
            admit_cloud_pass(gpu)?;
        }
        let noise = self.shared.read(gpu)?;
        if self.gpu.is_none() {
            self.gpu = Some(CloudGpu::new(gpu, &self.shared, noise, pipelines)?);
        }
        let state = self.gpu.as_mut().unwrap();
        state.select_weather(gpu, self.authored.weather.as_ref())?;
        state.generate_weather(gpu);
        gpu.insert_debug_marker("world.clouds.raymarch");
        state.pass.prepare(
            view,
            gpu,
            VolumeInputs {
                extent,
                depth,
                source: &state.noise,
                sampler: &state.sampler,
                weather: Some(authored::weather_bindings(
                    state.weather_override.as_ref().map(|v| &v.0),
                    &state.weather,
                )),
                wind_sampler: None,
                wind_field,
            },
            offset.is_some() && clouds.temporal_blend > 0.0,
            |valid, grid| {
                uniform.view = uniform.view.with_history(valid).with_extent(grid);
                uniform.hero_noise_phase[2..]
                    .copy_from_slice(&offset.unwrap_or_default().to_array());
                uniform
            },
        )?;
        if state.pass.history_written() {
            self.history.stage(frame, view.view, view.temporal, sample);
        }
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(state) = &self.gpu {
            state.pass.record(pass);
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.shared.clear();
        self.pipelines = None;
        self.gpu = None;
        self.history = ViewHistory::default();
        self.presentations.clear();
    }
}

const WORKGROUPS: [[u32; 3]; 2] = [
    crate::shader::builtin::CLOUDS_3D_RAYMARCH_WORKGROUP_SIZE,
    crate::shader::builtin::CLOUDS_3D_RESOLVE_HISTORY_WORKGROUP_SIZE,
];
