use std::{collections::HashMap, sync::Once};

use crate::shader::builtin::GODRAYS_3D;
use bytemuck::{Pod, Zeroable};
use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_core::{Diagnostic, DiagnosticSeverity, Vec2};
use nara_ecs::World;
use nara_render_3d::{DirectionalLight, RenderFeature3d, RenderFeature3dPrepare};
use nara_render_core::{ExtractedView, RenderFramePacket, ViewDimension, gpu::WgpuRenderError};

use crate::gpu::{
    CascadeUniform, VolumeAtmospheres, VolumeInputs, VolumePass, VolumeView, VolumeWind,
    bounded_celestial_radiance, repeat_linear_sampler, rgb, sampler_layout, shader_module,
    texture_layout, volume_extent, volume_texture, volume_wind,
};

/// Directional light scattering through drifting atmospheric dust, resolved per view.
pub use nara_render_data_3d::VolumetricGodrays3d;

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
        let pipelines = crate::gpu::VolumePipelines::new(
            gpu.device(),
            gpu.pipeline_cache(),
            LABEL,
            shader_module(gpu.device(), LABEL, GODRAYS_3D()),
            wgpu::BlendState {
                color: additive,
                alpha: additive,
            },
            false,
            &raymarch_inputs(),
        );
        let pass =
            VolumePass::new::<GodrayUniform>(gpu, LABEL, pipelines, false, (HISTORY, WORKGROUPS));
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
    compute_unavailable: bool,
    configs: HashMap<nara_render_core::RenderViewId, VolumetricGodrays3d>,
    prepared: Option<nara_render_core::RenderViewId>,
    atmospheres: VolumeAtmospheres,
    gpu: Option<GodrayGpu>,
}

impl RenderFeature3d for VolumetricGodraysFeature3d {
    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !VolumePass::supported(capabilities);
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::OPAQUE_DEPTH
                | nara_render_3d::FeatureFlags::REQUIRE_SHADOW_CASCADES,
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.configs.contains_key(&view.id)
    }

    fn lighting_history_key(&self, view: &ExtractedView) -> Option<u64> {
        self.configs
            .get(&view.id)
            .map(|config| u64::from(config.resolution_scale.to_bits()))
    }

    fn scratch_texture(
        &self,
        view: &ExtractedView,
    ) -> Option<nara_render_core::gpu::PooledTextureDescriptor> {
        self.configs
            .get(&view.id)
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

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.configs.clear();
        if self.compute_unavailable {
            return;
        }
        self.prepared = None;
        let mut global = None;
        let lights = world.try_query::<(nara_ecs::Entity, &DirectionalLight)>();
        for frame in frames {
            for view in frame
                .views()
                .iter()
                .filter(|v| v.dimension() == ViewDimension::ThreeD)
            {
                let config = frame
                    .view_override::<nara_render_data_3d::ResolvedAtmosphere>(view.id)
                    .map_or_else(
                        || {
                            world
                                .get::<VolumetricGodrays3d>(view.camera_entity)
                                .copied()
                                .or_else(|| {
                                    *global.get_or_insert_with(|| {
                                        nara_render_3d::global_godrays(world)
                                    })
                                })
                        },
                        |value| value.godrays,
                    );
                let Some(config) = config.map(VolumetricGodrays3d::sanitized).filter(|r| {
                    r.enabled && r.intensity > 0. && r.density > 0. && r.max_distance > 0.
                }) else {
                    continue;
                };
                let mask = nara_render_data::RenderLayers::from_mask(view.view_layers);
                if !lights.as_ref().is_some_and(|lights| {
                    lights.iter_manual(world).any(|(entity, light)| {
                        light.shadows_enabled
                            && light.intensity.is_finite()
                            && light.intensity > 0.
                            && world
                                .get::<nara_scene::spatial::InheritedVisibility>(entity)
                                .is_none_or(|visible| visible.get())
                            && mask.intersects(
                                world
                                    .get::<nara_render_data::RenderLayers>(entity)
                                    .copied()
                                    .unwrap_or_default(),
                            )
                    })
                }) {
                    warn_unavailable();
                    continue;
                }
                self.configs.insert(view.id, config);
            }
        }
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.atmospheres
            .capture(world, frames, |view| self.configs.contains_key(&view.id));
        if let Some(state) = &mut self.gpu {
            state.pass.prune_bindings(!self.configs.is_empty());
        }
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.prepared = None;
        if let Some(state) = &mut self.gpu {
            state.pass.clear_draw();
        }
        let Some(rays) = self.configs.get(&view.view.id) else {
            return Ok(());
        };
        let (Some(depth), Some(cascades)) = (view.opaque_depth, view.shadow_cascades) else {
            warn_unavailable();
            return Ok(());
        };
        let wind_field = board
            .get::<nara_render_3d::WindField3d>()
            .expect("view wind field");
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
        if !radiance.is_finite() || radiance.max_element() <= 0.0 {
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
        let vertical_phase = (crate::gpu::effective_temporal(view)
            .world_position_f64(VolumeView::origin(view))
            .y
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
        if self.gpu.is_none() {
            use crate::gpu::{VolumePipelines, VolumeStage};
            for stage in [VolumeStage::Raymarch, VolumeStage::Resolve] {
                VolumePipelines::admit(
                    gpu.gpu_context().into(),
                    false,
                    &raymarch_inputs(),
                    stage,
                    WORKGROUPS,
                )?;
            }
        }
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
        )?;
        self.prepared = Some(view.view.id);
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let id = board.attachments().view.id;
        if self.prepared == Some(id)
            && self.configs.contains_key(&id)
            && let Some(state) = &self.gpu
        {
            state.pass.record(pass);
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.prepared = None;
        self.gpu = None;
    }
}

fn warn_unavailable() {
    static WARN: Once = Once::new();
    WARN.call_once(|| {
        emit_diagnostic_to_tracing(&Diagnostic {
            severity: DiagnosticSeverity::Warning,
            code: Some("godrays_missing_directional_shadows".into()),
            message: "VolumetricGodrays3d requires this view's opaque depth, shadow cascades and a positive shadowed directional light.".into(),
            location: None,
        })
    });
}

const WORKGROUPS: [[u32; 3]; 2] = [
    crate::shader::builtin::GODRAYS_3D_RAYMARCH_WORKGROUP_SIZE,
    crate::shader::builtin::GODRAYS_3D_RESOLVE_HISTORY_WORKGROUP_SIZE,
];
