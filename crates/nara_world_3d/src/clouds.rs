use std::sync::Weak;

use crate::shader::builtin::{CLOUDS_3D, CLOUDS_NOISE_3D};
use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Component, World};
use nara_render_3d::{
    CLOUD_SHADOW_LABEL, CloudShadowProjection, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dView,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, ViewMapping,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};

use crate::gpu::{
    ComponentQuery, GpuInitialization, VolumeInputs, VolumePass, VolumeView, compute_pipeline,
    copy_uniform, finite, rgb, sampler_entry, sampler_layout, sanitized_tint, shader_module,
    texture_entry, texture_layout, uniform_entry, virtual_elapsed, volume_extent, volume_texture,
};

/// A world-wide cloud layer. The renderer uses the first enabled layer in ECS query order.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct VolumetricClouds3d {
    pub enabled: bool,
    /// Radius in metres of the planet beneath the view.
    pub planet_radius: f32,
    pub base_altitude: f32,
    pub layer_thickness: f32,
    pub coverage: f32,
    pub density: f32,
    pub detail_erosion: f32,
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

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CloudUniform {
    view: VolumeView,
    sun_direction: [f32; 4],
    sun_radiance: [f32; 4],
    ambient: [f32; 4],
    layer: [f32; 4],
    noise: [f32; 4],
    weather: [f32; 4],
    shape: [f32; 4],
    shadow: [f32; 4],
    steps: [u32; 4],
}

const CLOUD_LABEL: &str = "nara_volumetric_clouds";
const NOISE_LABEL: &str = "nara_clouds_noise";
const NOISE_SIZE: u32 = 64;
const WEATHER_SIZE: u32 = NOISE_SIZE * 2;
const SHADOW_SIZE: u32 = 256;
const SHADOW_EXTENT: Extent2d = Extent2d {
    width: SHADOW_SIZE,
    height: SHADOW_SIZE,
};

impl CloudUniform {
    fn new(clouds: VolumetricClouds3d, elapsed: f64, view: &RenderFeature3dView<'_>) -> Self {
        let origin = VolumeView::origin(view);
        let lighting = view.lighting;
        let ambient = rgb(clouds.ambient_tint)
            * (Vec3::splat(0.15) + lighting.ambient_color * 0.45 + lighting.sky_zenith * 0.20);
        let tangent = |height: f32| (height * (2.0 * clouds.planet_radius + height)).sqrt();
        let top = (clouds.base_altitude + clouds.layer_thickness).max(0.0);
        let distance = (1.25 * (tangent(origin.y.max(0.0)) + tangent(top))).max(20_000.0);
        let phase = |frequency| {
            VolumeView::advected_phase(view, clouds.wind_velocity, elapsed, frequency, 1.0)
        };
        let noise = phase(clouds.cloud_scale);
        let weather = phase(clouds.weather_scale);
        let mut shadow = [0.0; 4];
        if let Some(projection) = view.cloud_shadow {
            let corner = projection.origin_xz - Vec2::new(origin.x, origin.z);
            shadow = [corner.x, corner.y, projection.inv_extent.recip(), 0.0];
        }
        Self {
            view: VolumeView::new(
                view,
                volume_extent(view.view, clouds.resolution_scale),
                distance,
                clouds.temporal_blend,
            ),
            sun_direction: (-lighting.sun_direction).extend(0.0).to_array(),
            sun_radiance: lighting.sun_radiance.extend(0.0).to_array(),
            ambient: ambient.extend(0.0).to_array(),
            layer: [
                clouds.base_altitude,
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
                clouds.planet_radius,
                clouds.anvil_bias,
                clouds.forward_scattering,
                clouds.silver_lining,
            ],
            shadow,
            steps: [clouds.ray_steps, clouds.light_steps, 0, 0],
        }
    }
}

struct ShadowBindings {
    image: wgpu::TextureView,
    residency: Weak<()>,
    group: wgpu::BindGroup,
}

struct CloudGpu {
    pass: VolumePass,
    noise: wgpu::TextureView,
    weather: wgpu::TextureView,
    sampler: wgpu::Sampler,
    generate: wgpu::ComputePipeline,
    noise_bindings: wgpu::BindGroup,
    initialization: GpuInitialization,
    shadow: wgpu::ComputePipeline,
    shadow_bindings: Vec<ShadowBindings>,
}

impl CloudGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let device = gpu.device();
        let noise = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some(NOISE_LABEL),
                size: wgpu::Extent3d {
                    width: NOISE_SIZE,
                    height: NOISE_SIZE,
                    depth_or_array_layers: NOISE_SIZE,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D3,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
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
        let shader = shader_module(device, NOISE_LABEL, CLOUDS_NOISE_3D);
        let generate = compute_pipeline(device, &shader, None, "generate_noise");
        let noise_bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(NOISE_LABEL),
            layout: &generate.get_bind_group_layout(0),
            entries: &[texture_entry(0, &noise), texture_entry(1, &weather)],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some(NOISE_LABEL),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let compute = wgpu::ShaderStages::COMPUTE;
        let shader = shader_module(device, CLOUD_LABEL, CLOUDS_3D);
        let shadow = compute_pipeline(device, &shader, None, "project_shadow");
        let pass = VolumePass::new::<CloudUniform>(
            gpu,
            CLOUD_LABEL,
            shader,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            [
                "nara.world3d.clouds.history",
                "nara.world3d.clouds.geometry",
            ],
            &[
                texture_layout(
                    4,
                    compute,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D3,
                ),
                sampler_layout(5, compute, wgpu::SamplerBindingType::Filtering),
                texture_layout(
                    11,
                    compute,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D2,
                ),
            ],
        );
        Self {
            pass,
            noise,
            weather,
            sampler,
            generate,
            noise_bindings,
            initialization: GpuInitialization::default(),
            shadow,
            shadow_bindings: Vec::new(),
        }
    }

    fn generate_noise(&self, gpu: &mut RenderFeature3dPrepare<'_, '_>) {
        self.initialization.run(gpu, |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(NOISE_LABEL),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.generate);
            pass.set_bind_group(0, &self.noise_bindings, &[]);
            let groups = NOISE_SIZE.div_ceil(4);
            pass.dispatch_workgroups(groups, groups, groups);
        });
    }

    fn project_shadow(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        image: &wgpu::TextureView,
        residency: Weak<()>,
        uniform: &CloudUniform,
    ) -> Result<(), WgpuRenderError> {
        self.generate_noise(gpu);
        self.shadow_bindings
            .retain(|entry| entry.residency.strong_count() > 0);
        let cached = self
            .shadow_bindings
            .iter()
            .position(|entry| entry.image == *image && entry.residency.ptr_eq(&residency));
        let bindings = if let Some(index) = cached {
            self.shadow_bindings.remove(index)
        } else {
            let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(CLOUD_SHADOW_LABEL),
                layout: &self.shadow.get_bind_group_layout(0),
                entries: &[
                    uniform_entry::<CloudUniform>(self.pass.uniform(), 0),
                    texture_entry(4, &self.noise),
                    sampler_entry(5, &self.sampler),
                    texture_entry(10, image),
                    texture_entry(11, &self.weather),
                ],
            });
            ShadowBindings {
                image: image.clone(),
                residency,
                group,
            }
        };
        copy_uniform(gpu, CLOUD_SHADOW_LABEL, self.pass.uniform(), uniform)?;
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(CLOUD_SHADOW_LABEL),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.shadow);
        pass.set_bind_group(0, &bindings.group, &[]);
        pass.dispatch_workgroups(SHADOW_SIZE.div_ceil(8), SHADOW_SIZE.div_ceil(8), 1);
        if self.shadow_bindings.len() == 8 {
            self.shadow_bindings.remove(0);
        }
        self.shadow_bindings.push(bindings);
        Ok(())
    }
}

/// Raymarches and composites [`VolumetricClouds3d`] after transparent draws.
#[derive(Default)]
pub struct VolumetricCloudsFeature3d {
    query: ComponentQuery<VolumetricClouds3d>,
    config: Option<VolumetricClouds3d>,
    elapsed: f64,
    gpu: Option<CloudGpu>,
}

impl RenderFeature3d for VolumetricCloudsFeature3d {
    fn is_active_for_view(&self, _: &ExtractedView) -> bool {
        self.config.is_some()
    }

    fn scratch_texture(
        &self,
        view: &ExtractedView,
    ) -> Option<nara_render_core::gpu::PooledTextureDescriptor> {
        self.config
            .map(|config| volume_texture(view, config.resolution_scale))
    }

    fn shared_texture_outputs(
        &self,
        _: &ExtractedView,
    ) -> Vec<(&'static str, PooledTextureDescriptor)> {
        if self
            .config
            .is_some_and(|clouds| clouds.shadow_strength > 0.0)
        {
            vec![(
                CLOUD_SHADOW_LABEL,
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    ..PooledTextureDescriptor::target(
                        SHADOW_EXTENT,
                        wgpu::TextureFormat::Rgba16Float,
                    )
                },
            )]
        } else {
            Vec::new()
        }
    }

    fn cloud_shadow_projection(&self, view: &ExtractedView) -> Option<CloudShadowProjection> {
        let clouds = self.config.filter(|clouds| clouds.shadow_strength > 0.0)?;
        let ViewMapping::ThreeD(mapping) = view.mapping else {
            return None;
        };
        let eye = mapping.clip_to_world_matrix().z_axis;
        let position = mapping.camera_world_position().or_else(|| {
            if eye.w != 0.0 {
                Some(eye.truncate() / eye.w)
            } else {
                mapping.ray(Vec2::ZERO).map(|ray| ray.origin())
            }
        })?;
        let center = Vec2::new(position.x, position.z).as_dvec2();
        let texel = f64::from(clouds.shadow_extent) / f64::from(SHADOW_SIZE);
        let origin_xz =
            ((center / texel).round() * texel - f64::from(clouds.shadow_extent) * 0.5).as_vec2();
        Some(CloudShadowProjection {
            origin_xz,
            inv_extent: clouds.shadow_extent.recip(),
            strength: clouds.shadow_strength,
        })
    }

    fn prepare_shared_textures(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let (Some(clouds), Some((image, residency))) =
            (self.config, gpu.shared_texture(CLOUD_SHADOW_LABEL))
        {
            let uniform = CloudUniform::new(clouds, self.elapsed, view);
            let state = self.gpu.get_or_insert_with(|| CloudGpu::new(gpu));
            state.project_shadow(gpu, image, residency, &uniform)?;
        }
        Ok(())
    }

    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.config = self
            .query
            .first_enabled(world, |clouds| clouds.enabled)
            .map(VolumetricClouds3d::sanitized)
            .filter(|clouds| clouds.coverage > 0.0 && clouds.density > 0.0);
        if self.config.is_some() {
            self.elapsed = virtual_elapsed(world, frame);
        }
        if let Some(state) = &mut self.gpu {
            state.pass.prune_bindings(self.config.is_some());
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
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(state) = &mut self.gpu {
            state.pass.clear_draw();
        }
        let (Some(clouds), Some(depth)) = (self.config, view.opaque_depth) else {
            return Ok(());
        };
        let extent = volume_extent(view.view, clouds.resolution_scale);
        let mut uniform = CloudUniform::new(clouds, self.elapsed, view);
        let state = self.gpu.get_or_insert_with(|| CloudGpu::new(gpu));
        state.generate_noise(gpu);
        state.pass.prepare(
            view,
            gpu,
            VolumeInputs {
                extent,
                depth,
                source: &state.noise,
                sampler: &state.sampler,
                weather: Some(&state.weather),
            },
            |valid| {
                uniform.view = uniform.view.with_history(valid);
                uniform
            },
        )
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(state) = &self.gpu {
            state.pass.record(pass);
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
    }
}
