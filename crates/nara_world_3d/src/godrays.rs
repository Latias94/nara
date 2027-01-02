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
    lights: nara_ecs::CachedQuery<(nara_ecs::Entity, &'static DirectionalLight)>,
    compute_unavailable: bool,
    configs: HashMap<nara_render_core::RenderViewId, VolumetricGodrays3d>,
    prepared: Option<nara_render_core::RenderViewId>,
    atmospheres: VolumeAtmospheres,
    gpu: Option<GodrayGpu>,
    history: nara_render_core::gpu::ViewHistory<u64>,
    presentations: HashMap<
        nara_render_core::RenderViewId,
        (
            nara_render_core::RenderTarget,
            nara_render_core::RenderPresentationStamp,
        ),
    >,
    world: Option<nara_ecs::bevy_ecs::world::WorldId>,
}

fn cache_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn history_key(config: &VolumetricGodrays3d) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    [
        config.resolution_scale,
        config.max_distance,
        config.intensity,
        config.density,
        config.anisotropy,
        config.tint.r,
        config.tint.g,
        config.tint.b,
        config.tint.a,
        config.dust_scale,
        config.dust_strength,
    ]
    .map(cache_bits)
    .hash(&mut hash);
    config.ray_steps.hash(&mut hash);
    hash.finish()
}

impl RenderFeature3d for VolumetricGodraysFeature3d {
    fn name(&self) -> &'static str {
        "world.godrays"
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if self.world.replace(world.id()) != Some(world.id()) {
            self.history = Default::default();
            self.presentations.clear();
        }
        self.history.stage_retirements_retaining(
            |camera| world.get_entity(camera).is_ok(),
            frames,
            complete,
            |target| {
                world
                    .get_resource::<nara_render_core::RenderImageTargets>()
                    .is_some_and(|targets| targets.is_retained_target(target))
            },
        );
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
    fn retire_targets(
        &mut self,
        retired: &dyn Fn(
            nara_render_core::RenderTarget,
            nara_render_core::RenderPresentationStamp,
        ) -> bool,
    ) {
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
    fn finish_frame_extraction(&mut self, submitted: bool) {
        if submitted {
            self.history.finish_retirements(true);
            self.presentations
                .retain(|id, _| self.history.submitted(*id).is_some());
        } else {
            self.history.abort();
        }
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
        // Only discrete sampling changes cut shared lighting. The raymarch checks
        // its own per-view history against the full scattering configuration.
        self.configs.get(&view.id).map(|config| {
            (u64::from(cache_bits(config.resolution_scale)) << 32) | u64::from(config.ray_steps)
        })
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

        for frame in frames {
            for view in frame
                .views()
                .iter()
                .filter(|v| v.dimension() == ViewDimension::ThreeD)
            {
                if crate::gpu::is_debug_view(world, view) {
                    continue;
                }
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
                let mask = nara_render_3d::ViewVisibility::capture(world, view);
                if !self.lights.iter(world).any(|(entity, light)| {
                    light.shadows_enabled
                        && light.intensity.is_finite()
                        && light.intensity > 0.
                        && world
                            .get::<nara_scene::spatial::InheritedVisibility>(entity)
                            .is_none_or(|visible| visible.get())
                        && mask.sees(
                            entity,
                            world
                                .get::<nara_render_data::RenderLayers>(entity)
                                .copied()
                                .unwrap_or_default(),
                        )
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
        let wind_field = crate::gpu::required_wind(board.get::<nara_render_3d::WindField3d>())?;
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
            view: VolumeView::new(view, extent, rays.max_distance, rays.temporal_blend)
                .previous_grid(view, rays.resolution_scale),
            csm: CascadeUniform::relative_from(cascades, view.raster_origin()),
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
        let key = history_key(rays);
        let frame = gpu.frame_packet();
        let reuse = self.history.previous(frame, view.view, view.temporal) == Some(&key);
        let state = self.gpu.get_or_insert_with(|| GodrayGpu::new(gpu));
        state.pass.prepare(
            view,
            gpu,
            VolumeInputs {
                raymarch_scope: "world.godrays.raymarch",
                resolve_scope: "world.godrays.resolve",
                extent,
                scale: rays.resolution_scale,
                depth,
                source: (cascades.shadow_map, view.shadow_cascades_residency),
                sampler: &state.sampler,
                weather: None,
                wind_field,
                wind_sampler: Some(&state.wind_sampler),
            },
            reuse,
            |valid, writable, _| {
                uniform.view = uniform.view.with_history(valid, writable);
                uniform
            },
        )?;
        if state.pass.history_written() {
            self.history.stage(frame, view.view, view.temporal, key);
        }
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
        self.presentations.clear();
        self.history = Default::default();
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

#[test]
fn ray_history_changes_with_scattering_configuration() {
    use nara_core::{Mat4, ViewMapping3d};

    let mut world = World::new();
    world.spawn(nara_render_3d::DirectionalLight {
        shadows_enabled: true,
        intensity: 1.,
        ..Default::default()
    });
    let camera = world.spawn(crate::VolumetricGodrays3d::default()).id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let mut rays = crate::VolumetricGodraysFeature3d::default();
    rays.extract(&world, &[&frame]);
    let first = rays.lighting_history_key(&frame.views()[0]).unwrap();
    let view = &frame.views()[0];
    let scattering = history_key(&rays.configs[&view.id]);
    let mut config = world.get_mut::<VolumetricGodrays3d>(camera).unwrap();
    config.density *= 2.;
    rays.extract(&world, &[&frame]);
    assert_ne!(history_key(&rays.configs[&view.id]), scattering);
    assert_eq!(rays.lighting_history_key(view), Some(first));
    let scattering = history_key(&rays.configs[&view.id]);
    world
        .get_mut::<VolumetricGodrays3d>(camera)
        .unwrap()
        .intensity *= 2.;
    rays.extract(&world, &[&frame]);
    assert_ne!(history_key(&rays.configs[&view.id]), scattering);
    assert_eq!(rays.lighting_history_key(view), Some(first));
    world
        .get_mut::<VolumetricGodrays3d>(camera)
        .unwrap()
        .ray_steps += 1;
    rays.extract(&world, &[&frame]);
    assert_ne!(rays.lighting_history_key(&frame.views()[0]), Some(first));
}

#[test]
fn godray_history_ignores_signed_zero_and_prunes_retired_presentations() {
    let mut config = VolumetricGodrays3d {
        anisotropy: 0.0,
        ..Default::default()
    };
    let key = history_key(&config);
    config.anisotropy = -0.0;
    assert_eq!(key, history_key(&config));
    let mut world = World::new();
    let camera = world.spawn(config).id();
    let frame = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
        )],
    );
    let mut rays = VolumetricGodraysFeature3d::default();
    let id = frame.views()[0].id;
    let target = (frame.temporal_target(), frame.presentation_stamp());
    rays.begin_frame_extraction(&world, &[&frame], true);
    let temporal = nara_render_core::gpu::ViewTemporalContext {
        prev_world_to_clip: nara_core::Mat4::IDENTITY,
        prev_relative_world_to_clip: nara_core::Mat4::IDENTITY,
        prev_origin: nara_core::Vec3::ZERO,
        prev_forward: nara_core::Vec3::NEG_Z,
        world_origin_offset: [0.0; 3],
        time_seconds: 0.0,
        delta_seconds: 0.0,
        frame_index: 0,
        reset_geometry: false,
        reset_lighting: false,
        target: frame.temporal_target(),
        target_sequence: 1,
    };
    rays.history.stage(&frame, &frame.views()[0], temporal, key);
    rays.finish_target(&frame, true);
    rays.finish_frame_extraction(true);
    assert_eq!(rays.presentations.get(&id), Some(&target));
    rays.begin_frame_extraction(&world, &[], true);
    rays.finish_frame_extraction(false);
    assert_eq!(rays.presentations.len(), 1);
    rays.begin_frame_extraction(&world, &[], true);
    rays.finish_frame_extraction(true);
    assert!(rays.presentations.is_empty());
    rays.presentations.insert(id, target);
    rays.clear_caches();
    assert!(rays.presentations.is_empty());
}
