use crate::shader::builtin::GODRAYS_3D;
use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Vec2};
use nara_ecs::{Component, World};
use nara_render_3d::{RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{ExtractedView, RenderFramePacket, gpu::WgpuRenderError};

use crate::gpu::{
    CascadeUniform, ComponentQuery, VolumeInputs, VolumePass, VolumeView, finite, rgb,
    sampler_layout, sanitized_tint, shader_module, texture_layout, volume_extent, volume_texture,
};

/// Directional light scattering through drifting atmospheric dust. The first enabled component in ECS
/// query order supplies the settings for all views with a directional shadow map.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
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

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GodrayUniform {
    view: VolumeView,
    csm: CascadeUniform,
    sun_direction: [f32; 4],
    radiance: [f32; 4],
    scattering: [f32; 4],
    dust: [f32; 4],
    steps: [u32; 4],
}

const LABEL: &str = "nara_volumetric_godrays";

struct GodrayGpu {
    pass: VolumePass,
    sampler: wgpu::Sampler,
}

impl GodrayGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let sampler = gpu.device().create_sampler(&wgpu::SamplerDescriptor {
            label: Some(LABEL),
            compare: Some(wgpu::CompareFunction::GreaterEqual),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let additive = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };
        let compute = wgpu::ShaderStages::COMPUTE;
        let pass = VolumePass::new::<GodrayUniform>(
            gpu,
            LABEL,
            shader_module(gpu.device(), LABEL, GODRAYS_3D),
            wgpu::BlendState {
                color: additive,
                alpha: additive,
            },
            [
                "nara.world3d.godrays.history",
                "nara.world3d.godrays.geometry",
            ],
            &[
                texture_layout(
                    4,
                    compute,
                    wgpu::TextureSampleType::Depth,
                    wgpu::TextureViewDimension::D2Array,
                ),
                sampler_layout(5, compute, wgpu::SamplerBindingType::Comparison),
            ],
        );
        Self { pass, sampler }
    }
}

/// Raymarches the active directional shadow cascades and adds light after transparent draws.
#[derive(Default)]
pub struct VolumetricGodraysFeature3d {
    query: ComponentQuery<VolumetricGodrays3d>,
    config: Option<VolumetricGodrays3d>,
    gpu: Option<GodrayGpu>,
}

impl RenderFeature3d for VolumetricGodraysFeature3d {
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

    fn requires_shadow_cascades(&self) -> bool {
        true
    }

    fn extract(&mut self, world: &World, _: &RenderFramePacket) {
        self.config = self
            .query
            .first_enabled(world, |rays| rays.enabled)
            .map(VolumetricGodrays3d::sanitized)
            .filter(|rays| rays.intensity > 0.0 && rays.density > 0.0 && rays.max_distance > 0.0);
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
        let (Some(rays), Some(depth), Some(cascades)) =
            (self.config, view.opaque_depth, view.shadow_cascades)
        else {
            return Ok(());
        };
        let radiance = rgb(rays.tint) * cascades.light_radiance * rays.intensity;
        if radiance.max_element() <= 0.0 {
            return Ok(());
        }
        let extent = volume_extent(view.view, rays.resolution_scale);
        let phase = VolumeView::advected_phase(view, Vec2::ZERO, 0.0, rays.dust_scale, 256.0);
        let vertical_phase = (f64::from(VolumeView::origin(view).y) * f64::from(rays.dust_scale))
            .rem_euclid(256.0) as f32;
        let mut uniform = GodrayUniform {
            view: VolumeView::new(view, extent, rays.max_distance, rays.temporal_blend),
            csm: cascades.into(),
            sun_direction: (-cascades.light_direction).extend(0.0).to_array(),
            radiance: radiance.extend(0.0).to_array(),
            scattering: [
                rays.density,
                rays.anisotropy,
                rays.dust_strength,
                rays.dust_scale,
            ],
            dust: [phase.x, vertical_phase, phase.y, 0.0],
            steps: [rays.ray_steps, 0, 0, 0],
        };
        let state = self.gpu.get_or_insert_with(|| GodrayGpu::new(gpu));
        state.pass.prepare(
            view,
            gpu,
            VolumeInputs {
                extent,
                depth,
                source: cascades.shadow_map,
                sampler: &state.sampler,
                weather: None,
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
