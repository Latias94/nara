use std::sync::Once;

use crate::shader::builtin::GODRAYS_3D;
use bytemuck::{Pod, Zeroable};
use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_core::{Diagnostic, DiagnosticSeverity, Vec2};
use nara_ecs::World;
use nara_render_3d::{DirectionalLight, RenderFeature3d, RenderFeature3dPrepare};
use nara_render_core::{ExtractedView, RenderFramePacket, ViewDimension, gpu::WgpuRenderError};

use crate::gpu::{
    CascadeUniform, ComponentQuery, VolumeAtmospheres, VolumeInputs, VolumePass, VolumeView,
    VolumeWind, bounded_celestial_radiance, repeat_linear_sampler, rgb, sampler_layout,
    shader_module, texture_layout, volume_extent, volume_texture, volume_wind,
};

/// Directional light scattering through drifting atmospheric dust. The first enabled component in ECS
/// query order supplies the settings for all views with a directional shadow map.
pub use nara_render_data::VolumetricGodrays3d;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GodrayUniform {
    view: VolumeView,
    csm: CascadeUniform,
    sun_direction: [f32; 4],
    radiance: [f32; 4],
    scattering: [f32; 4],
    dust: [f32; 4],
    wind: VolumeWind,
    steps: [u32; 4],
}

const LABEL: &str = "nara_volumetric_godrays";
const HISTORY: [&str; 2] = [
    "nara.world3d.godrays.history",
    "nara.world3d.godrays.geometry",
];

struct GodrayGpu {
    pass: VolumePass,
    sampler: wgpu::Sampler,
    wind_sampler: wgpu::Sampler,
}

pub(crate) fn raymarch_inputs() -> [wgpu::BindGroupLayoutEntry; 3] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        texture_layout(
            4,
            compute,
            wgpu::TextureSampleType::Depth,
            wgpu::TextureViewDimension::D2Array,
        ),
        sampler_layout(5, compute, wgpu::SamplerBindingType::Comparison),
        sampler_layout(13, compute, wgpu::SamplerBindingType::Filtering),
    ]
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
        let pass = VolumePass::new::<GodrayUniform>(
            gpu,
            LABEL,
            shader_module(gpu.device(), LABEL, GODRAYS_3D()),
            wgpu::BlendState {
                color: additive,
                alpha: additive,
            },
            false,
            (
                HISTORY,
                [
                    crate::shader::builtin::GODRAYS_3D_RAYMARCH_WORKGROUP_SIZE,
                    crate::shader::builtin::GODRAYS_3D_RESOLVE_HISTORY_WORKGROUP_SIZE,
                ],
            ),
            &raymarch_inputs(),
        );
        Self {
            pass,
            sampler,
            wind_sampler: repeat_linear_sampler(gpu.device(), LABEL),
        }
    }
}

/// Raymarches the active directional shadow cascades and adds light after transparent draws.
#[derive(Default)]
pub struct VolumetricGodraysFeature3d {
    query: ComponentQuery<VolumetricGodrays3d>,
    lights: ComponentQuery<DirectionalLight>,
    config: Option<VolumetricGodrays3d>,
    atmospheres: VolumeAtmospheres,
    gpu: Option<GodrayGpu>,
}

impl RenderFeature3d for VolumetricGodraysFeature3d {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::OPAQUE_DEPTH
                | nara_render_3d::FeatureFlags::REQUIRE_SHADOW_CASCADES,
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
    }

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

    fn declare_history(
        &self,
        view: &ExtractedView,
        graph: &mut nara_render_core::gpu::ViewGraph<'_>,
    ) {
        if let Some(descriptor) = self.scratch_texture(view) {
            graph.history_textures(HISTORY.map(|slot| (slot, descriptor)), true);
        }
    }

    fn inspect_demand(&mut self, world: &World, _frames: &[&RenderFramePacket]) {
        self.config = self
            .query
            .first_enabled(world, |rays| rays.enabled)
            .map(|(_, settings)| settings)
            .map(VolumetricGodrays3d::sanitized)
            .filter(|rays| rays.intensity > 0.0 && rays.density > 0.0 && rays.max_distance > 0.0);
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.config.is_some()
            && frames
                .iter()
                .flat_map(|frame| frame.views())
                .any(|view| view.dimension() == ViewDimension::ThreeD)
            && self
                .lights
                .first_enabled(world, |light| {
                    light.shadows_enabled && light.intensity > 0.0
                })
                .is_none()
        {
            static WARN: Once = Once::new();
            WARN.call_once(|| emit_diagnostic_to_tracing(&Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: Some("godrays_missing_directional_shadows".into()),
                message: "VolumetricGodrays3d needs a DirectionalLight with shadows_enabled and positive intensity.".into(),
                location: None,
            }));
        }
        self.atmospheres
            .capture(world, frames, self.config.is_some());
        if let Some(state) = &mut self.gpu {
            state.pass.prune_bindings(self.config.is_some());
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let wind_field = board
            .get::<nara_render_3d::WindField3d>()
            .expect("view wind field");
        if let Some(state) = &mut self.gpu {
            state.pass.clear_draw();
        }
        let (Some(rays), Some(depth), Some(cascades)) =
            (self.config, view.opaque_depth, view.shadow_cascades)
        else {
            return Ok(());
        };
        let toward_caster = -cascades.light_direction;
        let direct = if cascades.is_dominant {
            view.lighting.sun_radiance
        } else {
            cascades.light_radiance
        }
        .to_vec3();
        // The CSM supplies the ray direction and occlusion. Use the closer celestial body's
        // illumination to bound the caster radiance when cameras have different skies.
        let incident = self.atmospheres.get(view).map_or(direct, |sky| {
            let celestial =
                if toward_caster.dot(sky.sun_direction) >= toward_caster.dot(sky.moon_direction) {
                    rgb(sky.sun_color) * sky.sun_intensity
                } else {
                    rgb(sky.moon_color) * sky.moon_intensity
                };
            bounded_celestial_radiance(celestial, direct)
        });
        let radiance = rgb(rays.tint) * incident * rays.intensity;
        if radiance.max_element() <= 0.0 {
            return Ok(());
        }
        let extent = volume_extent(view.view, rays.resolution_scale);
        let wind = volume_wind(wind_field);
        let phase = VolumeView::advected_phase(
            Some(view),
            &wind.1,
            (Vec2::ZERO, 0.0),
            true,
            f64::from(rays.dust_scale),
            256.0,
        );
        let vertical_phase = (view.temporal.world_position_f64(VolumeView::origin(view)).y
            * f64::from(rays.dust_scale))
        .rem_euclid(256.0) as f32;
        let mut uniform = GodrayUniform {
            view: VolumeView::new(view, extent, rays.max_distance, rays.temporal_blend),
            csm: cascades.into(),
            sun_direction: toward_caster.extend(0.0).to_array(),
            radiance: radiance.extend(0.0).to_array(),
            scattering: [
                rays.density,
                rays.anisotropy,
                rays.dust_strength,
                rays.dust_scale,
            ],
            dust: [phase.x, vertical_phase, phase.y, 0.0],
            wind: VolumeWind::new(view, wind),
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
                wind_field,
                wind_sampler: Some(&state.wind_sampler),
            },
            true,
            |valid, _| {
                uniform.view = uniform.view.with_history(valid);
                uniform
            },
        )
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
        self.gpu = None;
    }
}
