use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Component, World};
use nara_render_3d::{RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    ExtractedView, RenderFramePacket,
    gpu::WgpuRenderError,
    shader::builtin::{CLOUDS_3D, CLOUDS_NOISE_3D},
};

use crate::gpu::{
    ComponentQuery, GpuInitialization, VolumeInputs, VolumePass, VolumeView, compute_pipeline,
    finite, rgb, sampler_layout, sanitized_tint, shader_module, texture_entry, texture_layout,
    virtual_elapsed, volume_extent, volume_texture,
};

/// A world-wide cloud layer. The renderer uses the first enabled layer in ECS query order.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct VolumetricClouds3d {
    pub enabled: bool,
    pub base_altitude: f32,
    pub layer_thickness: f32,
    pub coverage: f32,
    pub density: f32,
    pub detail_erosion: f32,
    pub wind_velocity: Vec2,
    pub cloud_scale: f32,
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
            base_altitude: 140.0,
            layer_thickness: 130.0,
            coverage: 0.48,
            density: 0.045,
            detail_erosion: 0.35,
            wind_velocity: Vec2::new(4.5, 1.8),
            cloud_scale: 0.0022,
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
        Self {
            enabled: self.enabled,
            base_altitude: finite(self.base_altitude, defaults.base_altitude)
                .clamp(-16_000.0, 16_000.0),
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
    scattering: [f32; 4],
    steps: [u32; 4],
}

const CLOUD_LABEL: &str = "nara_volumetric_clouds";
const NOISE_LABEL: &str = "nara_clouds_noise";
const NOISE_SIZE: u32 = 64;
const CLOUD_DISTANCE: f32 = 20_000.0;

struct CloudGpu {
    pass: VolumePass,
    noise: wgpu::TextureView,
    sampler: wgpu::Sampler,
    generate: wgpu::ComputePipeline,
    noise_bindings: wgpu::BindGroup,
    initialization: GpuInitialization,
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
        let shader = shader_module(device, NOISE_LABEL, CLOUDS_NOISE_3D);
        let generate = compute_pipeline(device, &shader, None, "generate_noise");
        let noise_bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(NOISE_LABEL),
            layout: &generate.get_bind_group_layout(0),
            entries: &[texture_entry(0, &noise)],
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
        let pass = VolumePass::new::<CloudUniform>(
            gpu,
            CLOUD_LABEL,
            CLOUDS_3D,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            [
                texture_layout(
                    4,
                    compute,
                    wgpu::TextureSampleType::Float { filterable: true },
                    wgpu::TextureViewDimension::D3,
                ),
                sampler_layout(5, compute, wgpu::SamplerBindingType::Filtering),
            ],
        );
        Self {
            pass,
            noise,
            sampler,
            generate,
            noise_bindings,
            initialization: GpuInitialization::default(),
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
        let lighting = view.lighting;
        let ambient = rgb(clouds.ambient_tint)
            * (Vec3::splat(0.15) + lighting.ambient_color * 0.45 + lighting.sky_zenith * 0.20);
        let wind = |speed| {
            (f64::from(speed) * self.elapsed * f64::from(clouds.cloud_scale)).rem_euclid(1.0) as f32
        };
        let uniform = CloudUniform {
            view: VolumeView::new(view, extent),
            sun_direction: (-lighting.sun_direction).extend(0.0).to_array(),
            sun_radiance: lighting.sun_radiance.extend(0.0).to_array(),
            ambient: ambient.extend(0.0).to_array(),
            layer: [
                clouds.base_altitude,
                clouds.layer_thickness,
                clouds.coverage,
                clouds.density,
            ],
            noise: [
                wind(clouds.wind_velocity.x),
                wind(clouds.wind_velocity.y),
                clouds.cloud_scale,
                clouds.detail_erosion,
            ],
            scattering: [
                clouds.forward_scattering,
                clouds.silver_lining,
                CLOUD_DISTANCE,
                0.0,
            ],
            steps: [clouds.ray_steps, clouds.light_steps, 0, 0],
        };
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
            },
            &uniform,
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
