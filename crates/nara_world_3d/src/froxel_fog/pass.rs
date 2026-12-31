use super::tiles::{TileMask, build_masks, tile_count};
use crate::gpu::{repeat_linear_sampler, volume_noise::WorldVolumeNoise};
use nara_render_3d::{
    EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind, EffectPsoRecipeKey3d, EffectPsoView3d,
    PsoPrewarmOutcome,
};
use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::ResidencyBindGroupCache;
use nara_render_core::gpu::{ViewResourceMap, ViewTarget};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use bytemuck::{Pod, Zeroable};
use nara_core::Vec4;
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{AtmosphereLut, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data::RenderLayers;

use super::{
    MAX_FOG_VOLUMES, VolumetricFog3d,
    extraction::{FogExtraction, FogView, GpuFogVolume, GpuNoise},
};
use crate::{
    gpu::{
        PipelineKey, VolumeView, buffer_layout, compute_pipeline, finite,
        rebase_previous_raster_clip, sampler_entry, sampler_layout, shader_module,
        storage_image_layout, texture_entry, texture_layout, uniform_buffer,
    },
    shader::builtin::{FROXEL_APPLY, FROXEL_INJECT, FROXEL_LIGHT, FROXEL_TEMPORAL_INTEGRATE},
};

/// Optional world resource counting bind groups created by the four froxel passes.
/// Read the difference between submissions to isolate fog from other feature work.
#[derive(nara_ecs::Resource, Default, Clone)]
pub struct FroxelBindingStats(Arc<AtomicU64>);
impl FroxelBindingStats {
    #[must_use]
    pub fn created(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const COMPUTE: wgpu::ShaderStages = wgpu::ShaderStages::COMPUTE;
const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
const FILTERABLE: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
type ViewKey = (RenderTarget, RenderViewId);

/// Height fog and local media lit through the stock 3D view's lights and shadows.
#[derive(Default)]
pub struct VolumetricFogFeature3d {
    shared: WorldVolumeNoise,
    compute_unavailable: bool,
    extraction: FogExtraction,
    binding_stats: Option<FroxelBindingStats>,
    gpu: Option<FogGpu>,
    budget: crate::gpu::retention::EpochBudget,
    limit: u64,
    world: Option<WorldId>,
}

const OWNER: EffectPsoOwnerId = EffectPsoOwnerId("nara.world.froxel_fog");
const INJECT: u64 = 0;
const LIGHT: u64 = 1;
const INTEGRATE: u64 = 2;
const COMPOSITE: u64 = 3;

impl VolumetricFogFeature3d {
    fn recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        if self.compute_unavailable {
            return;
        }
        self.shared.collect(out, false);
        let fixed = EffectPsoView3d {
            color_format: FORMAT,
            depth_format: None,
            sample_count: 1,
        };
        for (variant, pass, target) in [
            (INJECT, EffectPsoPassKind::Compute, fixed),
            (LIGHT, EffectPsoPassKind::OpaqueComposite, fixed),
            (INTEGRATE, EffectPsoPassKind::Compute, fixed),
            (COMPOSITE, EffectPsoPassKind::OpaqueComposite, *view),
        ] {
            if variant == COMPOSITE && target.depth_format.is_none() {
                continue;
            }
            let key = EffectPsoRecipeKey3d {
                owner: OWNER,
                pass,
                view: target,
                variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }

    pub(crate) fn with_noise(shared: WorldVolumeNoise) -> Self {
        Self {
            shared,
            ..Default::default()
        }
    }

    /// Submitted vs applied local fog volumes across views captured in the latest frame.
    #[must_use]
    pub const fn volume_stats(&self) -> nara_render_data_3d::WorldBudgetCount3d {
        self.extraction.volume_stats
    }
}

impl RenderFeature3d for VolumetricFogFeature3d {
    fn collect_pso_recipes(&self, view: &EffectPsoView3d, out: &mut Vec<EffectPsoRecipeKey3d>) {
        if !self.extraction.views.is_empty() {
            self.recipes(view, out);
        }
    }
    fn prewarm_pso(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        if key.owner != OWNER {
            return self.shared.prewarm(ctx, key);
        }
        let variant = key.variant;
        let composite = PipelineKey::effect(key.view);
        match (key.pass, variant) {
            (EffectPsoPassKind::Compute, INJECT | INTEGRATE)
            | (EffectPsoPassKind::OpaqueComposite, LIGHT) => {}
            (EffectPsoPassKind::OpaqueComposite, COMPOSITE) if composite.is_some() => {}
            _ => return PsoPrewarmOutcome::Unsupported,
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device != *ctx.device)
        {
            self.gpu = None;
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.pipelines.resident(variant, composite))
        {
            return PsoPrewarmOutcome::Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return PsoPrewarmOutcome::Pending;
        }
        if variant == LIGHT && ctx.scene_lighting_layout.is_none() {
            return PsoPrewarmOutcome::Unsupported;
        }
        // Both compute layouts are built even when prewarming a raster variant.
        let supported =
            |v| admit_fog(ctx.device.into(), v, composite, key.view.sample_count).is_ok();
        if !supported(variant)
            || (self.gpu.is_none() && ![INJECT, INTEGRATE].into_iter().all(supported))
        {
            return PsoPrewarmOutcome::Unsupported;
        }
        let gpu = self.gpu.get_or_insert_with(|| FogGpu::new(ctx.device));
        gpu.pipelines
            .ensure(ctx, variant, composite, key.view.sample_count);
        PsoPrewarmOutcome::Resident { cache_hit: false }
    }
    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        OWNER.shader_fingerprint(&[
            FROXEL_INJECT(),
            FROXEL_LIGHT(),
            FROXEL_TEMPORAL_INTEGRATE(),
            FROXEL_APPLY(),
            crate::shader::builtin::CLOUDS_NOISE_3D(),
        ])
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute_storage_textures_count(2);
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::SCENE_LIGHTING
                | nara_render_3d::FeatureFlags::SHADOW_CASCADES,
            shared_reads: &[nara_render_3d::FeatureTextureRead {
                key: crate::CLOUD_LIGHT_MASK,
                hook: nara_render_3d::FeatureHook::Prepare,
                optional: true,
            }],
            shared_writes: &[nara_render_3d::FeatureTextureWrite {
                key: AtmosphereLut::TEXTURE,
                hook: nara_render_3d::FeatureHook::Prepare,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::OpaqueComposite,
            )
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if let Some(gpu) = &mut self.gpu {
            let retained = |target| {
                world
                    .get_resource::<nara_render_core::RenderImageTargets>()
                    .is_some_and(|targets| targets.is_retained_target(target))
            };
            gpu.views.begin_retaining(
                ViewTarget::Temporal,
                frames,
                complete,
                |v| {
                    v.inject.begin_frame();
                    v.light.begin_frame();
                    v.integrate.begin_frame();
                    v.apply.begin_frame();
                    v.world == world.id() && world.get_entity(v.camera).is_ok()
                },
                retained,
            );
        }
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        if let Some(gpu) = &mut self.gpu {
            gpu.views.finish_retirements(submitted);
            if !submitted {
                for view in gpu.views.values_mut() {
                    view.finish(None);
                }
            }
        }
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if let Some(gpu) = &mut self.gpu {
            let stamp = gpu
                .views
                .finish_target(ViewTarget::Temporal, frame, submitted)
                .then(|| frame.presentation_stamp());
            gpu.views.retain(|&(target, _), view| {
                target != frame.temporal_target() || view.finish(stamp)
            });
        }
    }
    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        if let Some(gpu) = &mut self.gpu {
            gpu.views.retain(|&(target, _), view| {
                view.last_sample
                    .is_none_or(|(stamp, _)| !retired(target, stamp))
            });
        }
    }
    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.extraction.views.clear();
            return;
        }
        self.limit = nara_render_core::gpu::RenderMemoryPressure::budget(world)
            .max_active_texture_bytes
            .unwrap_or(u64::MAX);
        self.binding_stats = world.get_resource::<FroxelBindingStats>().cloned();
        self.extraction.capture(world, frames);
        debug_assert!(self.extraction.views.is_empty() || self.extraction.has_demand(world));
        self.world = Some(world.id());
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction.views.contains_key(&view.id)
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: nara_render_core::gpu::GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        let [width, height, slices] = self
            .extraction
            .views
            .get(&view.id)?
            .settings
            .grid_dimensions
            .0;
        Some(volume_descriptor(width, height, slices))
    }

    fn publish_view_metadata(
        &self,
        view: &ExtractedView,
        metadata: &mut nara_render_3d::ViewMetadata,
    ) {
        if let Some(fog) = self.extraction.views.get(&view.id) {
            metadata.insert(AtmosphereLut { range: fog.range() });
        }
    }

    fn scratch_texture(&self, view: &ExtractedView) -> Option<PooledTextureDescriptor> {
        let [width, height, slices] = self
            .extraction
            .views
            .get(&view.id)?
            .settings
            .grid_dimensions
            .0;
        let columns = atlas_columns(width, slices);
        let extent = Extent2d::new(width * columns, height * slices.div_ceil(columns))?;
        Some(PooledTextureDescriptor::target(extent, FORMAT))
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let fog =
            self.extraction
                .views
                .get(&view.view.id)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "missing extracted froxel fog view",
                ))?;
        let (
            Some(depth),
            Some(lights),
            Some(atlas),
            Some(lighting_layout),
            (integrated, residency),
            Some(world),
        ) = (
            view.raster_depth,
            view.scene_lighting_group,
            gpu.scratch_texture(),
            gpu.scene_lighting_layout().cloned(),
            board.write(AtmosphereLut::TEXTURE)?,
            self.world,
        )
        else {
            return Err(WgpuRenderError::InvalidTarget(
                "missing froxel fog attachments",
            ));
        };
        let device = gpu.device();
        if self
            .gpu
            .as_ref()
            .is_some_and(|state| state.device != *device)
        {
            self.gpu = None;
        }
        for variant in [INJECT, LIGHT, INTEGRATE, COMPOSITE] {
            if self
                .gpu
                .as_ref()
                .is_none_or(|state| !state.pipelines.resident(variant, Some(view.into())))
            {
                admit_fog(
                    gpu.gpu_context().into(),
                    variant,
                    Some(view.into()),
                    view.sample_count,
                )?;
            }
        }
        let noise = fog
            .noise_revision
            .map(|_| self.shared.read(gpu))
            .transpose()?;
        let state = self.gpu.get_or_insert_with(|| FogGpu::new(device));
        let FogGpu {
            pipelines,
            views,
            upload,
            white,
            ..
        } = state;
        let ctx = EffectPsoContext3d {
            per_sample_shading: gpu
                .gpu_context()
                .adapter()
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING),
            device,
            scene_lighting_layout: Some(&lighting_layout),
            pipeline_cache: gpu.pipeline_cache(),
            allow_dispatch: true,
        };
        for variant in [INJECT, LIGHT, INTEGRATE, COMPOSITE] {
            pipelines.ensure(&ctx, variant, Some(view.into()), view.sample_count);
        }
        let key = (view.temporal.target, view.view.id);
        let [width, height, slices] = fog.settings.grid_dimensions.0;
        let epoch = gpu.gpu_context().epoch();
        views.bind_epoch(epoch);
        let budget = self.budget.get(epoch, self.limit);
        let resources = views.try_prepare(
            key,
            gpu.frame_packet().presentation_stamp(),
            |r| {
                r.world == world
                    && r.camera == view.view.camera_entity
                    && r.dimensions == fog.settings.grid_dimensions.0
            },
            || FogTargets::new(gpu, fog, view, world, budget),
        )?;
        gpu.retain_for_submission(resources.charge.clone());
        let cloud = board.optional_read(crate::CLOUD_LIGHT_MASK)?;
        let atlas = TextureBinding::new(atlas, gpu.scratch_residency());
        let integrated = TextureBinding::new(integrated, Some(residency));
        let previous = resources
            .last_sample
            .map(|(_, sample)| sample)
            .filter(|sample| {
                !view.temporal.reset_lighting
                    && sample.sequence.checked_add(1) == Some(view.temporal.target_sequence)
                    && sample.settings == fog.settings
                    && sample.layers == fog.layers
                    && sample.noise_revision == fog.noise_revision
            });
        let previous_texture =
            TextureBinding::new(&resources.history[1 - resources.history_write], None);
        let current_texture =
            TextureBinding::new(&resources.history[resources.history_write], None);
        let parameters = FogParameters::new(
            view,
            fog,
            previous,
            board
                .get::<nara_render_3d::ProjectedLightMask>()
                .copied()
                .filter(|_| cloud.is_some()),
        )?;
        resources.upload(gpu, upload, &parameters, fog, view)?;
        // An inactive noise slot needs a valid D3 binding but is never sampled.
        let source = noise.as_ref().unwrap_or(&resources.history[0]);
        let inject = cached_group(
            &mut resources.inject,
            [TextureBinding::new(source, None)],
            |[noise]| {
                make_group(
                    self.binding_stats.as_ref(),
                    device,
                    "froxel injection",
                    &pipelines.inject_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        bound_buffer(1, &resources.volumes),
                        texture_entry(2, &resources.medium),
                        bound_buffer(3, &resources.tile_buffer),
                        bound_buffer(4, &resources.noise),
                        texture_entry(5, &noise.view),
                        sampler_entry(6, &pipelines.periodic),
                    ],
                )
            },
        );

        let cloud = match cloud {
            Some((texture, token)) => TextureBinding::new(texture, Some(token)),
            None => {
                if white.is_none() {
                    *white = Some(gpu.white_image()?);
                }
                TextureBinding::new(white.as_ref().unwrap(), None)
            }
        };
        let light = cached_group(&mut resources.light, [cloud], |[cloud]| {
            make_group(
                self.binding_stats.as_ref(),
                device,
                "froxel lighting",
                &pipelines.light_layout,
                &[
                    bound_buffer(0, &resources.uniform),
                    texture_entry(1, &resources.medium),
                    texture_entry(2, &cloud.view),
                    sampler_entry(3, &pipelines.linear),
                ],
            )
        });
        let integrate = cached_group(
            &mut resources.integrate,
            [
                atlas.clone(),
                previous_texture,
                current_texture,
                integrated.clone(),
            ],
            |[atlas, previous, current, integrated]| {
                make_group(
                    self.binding_stats.as_ref(),
                    device,
                    "froxel integration",
                    &pipelines.integrate_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        texture_entry(1, &atlas.view),
                        texture_entry(2, &previous.view),
                        sampler_entry(3, &pipelines.linear),
                        texture_entry(4, &current.view),
                        texture_entry(5, &integrated.view),
                    ],
                )
            },
        );
        let variant = usize::from(view.sample_count > 1);
        let (apply_layout, _) = &pipelines.apply[variant];
        let depth = TextureBinding::new(depth, view.raster_depth_residency);
        resources.composite = Some(cached_group(
            &mut resources.apply,
            [depth, integrated],
            |[depth, integrated]| {
                make_group(
                    self.binding_stats.as_ref(),
                    device,
                    "froxel composite",
                    apply_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        texture_entry(1, &depth.view),
                        texture_entry(2, &integrated.view),
                        sampler_entry(3, &pipelines.linear),
                    ],
                )
            },
        ));
        gpu.insert_debug_marker("world.froxel_fog");
        dispatch(
            gpu,
            "nara_froxel_injection",
            pipelines.inject.as_ref().unwrap(),
            &inject,
            crate::shader::builtin::dispatch::dispatch_workgroups_3d(
                [width, height, slices],
                crate::shader::builtin::FROXEL_INJECT_CS_MAIN_WORKGROUP_SIZE,
            ),
        );
        {
            // The stock PBR lighting layout exposes its cluster and shadow resources to
            // fragment shaders. Shade each froxel once in a viewport-independent atlas.
            let mut pass = gpu.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("froxel lighting"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &atlas.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(pipelines.light.as_ref().unwrap());
            pass.set_bind_group(0, lights, &[]);
            pass.set_bind_group(1, &light, &[]);
            pass.draw(0..3, 0..1);
        }
        dispatch(
            gpu,
            "nara_froxel_integration",
            pipelines.integrate.as_ref().unwrap(),
            &integrate,
            crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                [width, height],
                crate::shader::builtin::FROXEL_TEMPORAL_INTEGRATE_CS_MAIN_WORKGROUP_SIZE,
            ),
        );
        gpu.record_draw_calls(2);
        resources.pending_sample = Some(HistorySample {
            settings: fog.settings,
            noise_revision: fog.noise_revision,
            layers: fog.layers,
            sequence: view.temporal.target_sequence,
            jitter: parameters.temporal[0],
        });
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let key = (view.temporal.target, view.view.id);
        let (pipeline, group) = self
            .gpu
            .as_mut()
            .and_then(|gpu| {
                Some((
                    gpu.pipelines.composites.get(&view.into())?,
                    gpu.views.get_mut(&key)?.composite.take()?,
                ))
            })
            .ok_or(WgpuRenderError::InvalidTarget(
                "froxel fog was not prepared",
            ))?;
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.shared.clear();
        self.gpu = None;
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct FogParameters {
    clip_to_relative: [[f32; 4]; 4],
    relative_to_prev_clip: [[f32; 4]; 4],
    viewport: [f32; 4],
    grid: [u32; 4],
    view_depth_axis: [f32; 4],
    prev_depth_axis: [f32; 4],
    origin_exposure: [f32; 4],
    distance: [f32; 4],
    density: [f32; 4],
    albedo_phase: [f32; 4],
    ambient_sky: [f32; 4],
    sky_horizon: [f32; 4],
    sky_zenith: [f32; 4],
    emissive: [f32; 4],
    temporal: [f32; 4],
    cloud_bounds: [f32; 4],
    cloud_direction: [f32; 4],
}

impl FogParameters {
    fn new(
        view: &RenderFeature3dView<'_>,
        fog: &FogView,
        previous: Option<HistorySample>,
        projection: Option<nara_render_3d::ProjectedLightMask>,
    ) -> Result<Self, WgpuRenderError> {
        let settings = fog.settings;
        let [width, height, slices] = settings.grid_dimensions.0;
        let origin = VolumeView::origin(view);
        let clip = view.raster_relative_world_to_clip;
        let clip_to_relative = clip.inverse();
        if !clip_to_relative.is_finite() {
            return Err(WgpuRenderError::InvalidTarget("invalid froxel projection"));
        }
        let depth_axis = VolumeView::axis(view);
        let previous_clip = view.prev_raster_relative_world_to_clip;
        let prev_axis = VolumeView::previous_axis(view);
        // Temporal cameras already share the current local basis after a world rebase.
        let origin_delta = origin.as_dvec3() - view.temporal.prev_origin.as_dvec3();
        let relative_to_prev_clip =
            rebase_previous_raster_clip(previous_clip, origin, view.temporal.prev_origin);
        let previous = previous.filter(|_| {
            VolumeView::usable_projection(relative_to_prev_clip)
                && prev_axis != nara_core::Vec3::ZERO
        });
        let viewport = view.viewport;
        let mut cloud_bounds = projection.map_or([0.0; 4], |cloud| cloud.uniform());
        cloud_bounds[0] -= origin.x;
        cloud_bounds[1] -= origin.z;
        // Halton base 2 gives a sub-slice position. Wrap the index while retaining the
        // prior sample's exact offset for reprojection across the wrap.
        let jitter = if settings.temporal_blend > 0.0 {
            ((view.temporal.frame_index % 1024 + 1).reverse_bits() >> 21) as f32 / 2048.0
        } else {
            0.5
        };
        Ok(Self {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            relative_to_prev_clip: relative_to_prev_clip.to_cols_array_2d(),
            viewport: [
                viewport.physical_x as f32,
                viewport.physical_y as f32,
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            ],
            grid: [width, height, slices, fog.volumes.len() as u32],
            view_depth_axis: depth_axis.extend(0.0).to_array(),
            prev_depth_axis: prev_axis
                .extend(prev_axis.as_dvec3().dot(origin_delta) as f32)
                .to_array(),
            origin_exposure: origin.extend(view.fog_uniform[4][3]).to_array(),
            distance: fog.range(),
            density: [
                settings.base_density,
                settings.height_falloff,
                (f64::from(settings.base_height)
                    - crate::gpu::effective_temporal(view)
                        .world_position_f64(origin)
                        .y) as f32,
                settings.extinction_scale,
            ],
            albedo_phase: settings
                .albedo
                .to_vec3()
                .extend(settings.anisotropy)
                .to_array(),
            ambient_sky: settings
                .ambient_inscatter
                .to_vec3()
                .extend(settings.sky_coupling)
                .to_array(),
            sky_horizon: view
                .lighting
                .sky_horizon
                .to_vec3()
                .map(|value| finite(value, 0.0).max(0.0))
                .extend(0.0)
                .to_array(),
            sky_zenith: view
                .lighting
                .sky_zenith
                .to_vec3()
                .map(|value| finite(value, 0.0).max(0.0))
                .extend(0.0)
                .to_array(),
            emissive: settings.emissive_color.to_vec3().extend(0.0).to_array(),
            temporal: [
                jitter,
                previous.map_or(0.5, |sample| sample.jitter),
                previous.map_or(0.0, |_| settings.temporal_blend),
                atlas_columns(width, slices) as f32,
            ],
            cloud_bounds,
            cloud_direction: projection
                .map_or(Vec4::ZERO, |cloud| cloud.light_direction.extend(0.0))
                .to_array(),
        })
    }
}

#[derive(Clone, Copy)]
struct HistorySample {
    noise_revision: Option<u64>,
    settings: VolumetricFog3d,
    layers: RenderLayers,
    sequence: u64,
    jitter: f32,
}

struct FogGpu {
    device: wgpu::Device,
    white: Option<wgpu::TextureView>,
    pipelines: FogPipelines,
    views: ViewResourceMap<ViewKey, FogTargets>,
    upload: Vec<u8>,
}

impl FogGpu {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            pipelines: FogPipelines::new(device),
            white: None,
            views: Default::default(),
            upload: Vec::new(),
        }
    }
}

impl FogTargets {
    fn finish(&mut self, submitted: Option<RenderPresentationStamp>) -> bool {
        let resources = self;
        let sample = resources.pending_sample.take();
        resources.composite = None;
        if let Some(stamp) = submitted {
            resources.last_sample = sample.map(|sample| (stamp, sample));
            resources.history_write ^= 1;
        }
        resources.last_sample.is_some()
    }
}

struct FogTargets {
    charge: nara_render_core::gpu::GpuByteReservation,
    world: WorldId,
    camera: Entity,
    dimensions: [u32; 3],
    uniform: wgpu::Buffer,
    volumes: wgpu::Buffer,
    masks: Vec<TileMask>,
    tile_buffer: wgpu::Buffer,
    noise: wgpu::Buffer,
    medium: wgpu::TextureView,
    // The command buffer holds its bindings through completion. Retiring this view drops both
    // history volumes instead of holding them in the general-purpose idle texture pool.
    history: [wgpu::TextureView; 2],
    history_write: usize,
    inject: Groups<1>,
    light: Groups<1>,
    integrate: Groups<4>,
    apply: Groups<2>,
    composite: Option<wgpu::BindGroup>,
    last_sample: Option<(RenderPresentationStamp, HistorySample)>,
    pending_sample: Option<HistorySample>,
}

impl FogTargets {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        fog: &FogView,
        view: &RenderFeature3dView<'_>,
        world: WorldId,
        budget: &nara_render_core::gpu::GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let dimensions = fog.settings.grid_dimensions.0;
        let [width, height, slices] = dimensions;
        // One double-depth medium and two RGBA16F history volumes.
        let bytes = u64::from(width) * u64::from(height) * u64::from(slices) * 32;
        let charge = budget.reserve(bytes).ok_or(WgpuRenderError::ByteBudget {
            resource: "froxel volumes",
            requested: bytes,
            used: budget.used(),
            limit: budget.limit(),
        })?;
        let uniform = uniform_buffer::<FogParameters>(gpu, "froxel parameters");
        let mut storage = |label, size: usize| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let volumes = storage(
            "nara_froxel_local_volumes",
            MAX_FOG_VOLUMES * size_of::<GpuFogVolume>(),
        );
        let noise = storage("nara_froxel_noise", MAX_FOG_VOLUMES * size_of::<GpuNoise>());
        let masks = vec![TileMask::default(); tile_count(dimensions)];
        let tile_buffer = storage("nara_froxel_masks", masks.len() * size_of::<TileMask>());
        let medium = make_volume(gpu, "froxel media", width, height, 2 * slices);
        let history =
            std::array::from_fn(|_| make_volume(gpu, "froxel history", width, height, slices));
        Ok(Self {
            charge,
            world,
            camera: view.view.camera_entity,
            dimensions,
            uniform,
            volumes,
            masks,
            noise,
            tile_buffer,
            medium,
            history,
            history_write: 0,
            inject: Groups::new(2, 3),
            light: Groups::new(8, 3),
            integrate: Groups::new(8, 3),
            apply: Groups::new(8, 3),
            composite: None,
            last_sample: None,
            pending_sample: None,
        })
    }

    fn upload(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &mut Vec<u8>,
        parameters: &FogParameters,
        fog: &FogView,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        build_masks(
            &mut self.masks,
            self.dimensions,
            view.raster_relative_world_to_clip,
            nara_core::Vec3::from_slice(&parameters.view_depth_axis),
            parameters.distance,
            fog.volumes.iter().map(|c| c.bounds),
        );
        let origin = crate::gpu::effective_temporal(view)
            .world_position_f64(VolumeView::origin(view))
            .to_array();
        bytes.clear();
        bytes.extend_from_slice(bytemuck::bytes_of(parameters));
        let volumes = bytes.len();
        for c in &fog.volumes {
            bytes.extend_from_slice(bytemuck::bytes_of(&c.volume));
        }
        let noise = bytes.len();
        for c in &fog.volumes {
            bytes.extend_from_slice(bytemuck::bytes_of(&GpuNoise::pack(
                c.noise,
                origin,
                fog.elapsed,
            )));
        }
        let masks = bytes.len();
        bytes.extend_from_slice(bytemuck::cast_slice(&self.masks));
        let source = gpu.upload_buffer("froxel upload", wgpu::BufferUsages::COPY_SRC, bytes)?;
        for (buffer, range) in [
            (&self.uniform, 0..volumes),
            (&self.volumes, volumes..noise),
            (&self.noise, noise..masks),
            (&self.tile_buffer, masks..bytes.len()),
        ] {
            if !range.is_empty() {
                gpu.encoder().copy_buffer_to_buffer(
                    &source,
                    range.start as u64,
                    buffer,
                    0,
                    range.len() as u64,
                );
            }
        }
        Ok(())
    }
}

struct FogPipelines {
    inject_layout: wgpu::BindGroupLayout,
    light_layout: wgpu::BindGroupLayout,
    integrate_layout: wgpu::BindGroupLayout,
    apply: [(wgpu::BindGroupLayout, wgpu::PipelineLayout); 2],
    composite_shader: wgpu::ShaderModule,
    inject_shader: wgpu::ShaderModule,
    light_shader: wgpu::ShaderModule,
    integrate_shader: wgpu::ShaderModule,
    inject: Option<wgpu::ComputePipeline>,
    light: Option<wgpu::RenderPipeline>,
    integrate: Option<wgpu::ComputePipeline>,
    composites: HashMap<PipelineKey, wgpu::RenderPipeline>,
    linear: wgpu::Sampler,
    periodic: wgpu::Sampler,
}

struct FogLayoutEntries {
    inject: [wgpu::BindGroupLayoutEntry; 7],
    light: [wgpu::BindGroupLayoutEntry; 4],
    integrate: [wgpu::BindGroupLayoutEntry; 6],
}

fn fog_layout_entries() -> FogLayoutEntries {
    use wgpu::{
        BufferBindingType, SamplerBindingType,
        TextureViewDimension::{D2, D3},
    };
    let uniform = |visibility| buffer_layout(0, visibility, BufferBindingType::Uniform);
    let storage = |binding| wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: FORMAT,
            view_dimension: D3,
        },
        ..storage_image_layout(binding)
    };
    let sample = |binding, stage, dimension| texture_layout(binding, stage, FILTERABLE, dimension);
    let linear = |stage| sampler_layout(3, stage, SamplerBindingType::Filtering);
    FogLayoutEntries {
        inject: [
            uniform(COMPUTE),
            buffer_layout(1, COMPUTE, BufferBindingType::Storage { read_only: true }),
            storage(2),
            buffer_layout(3, COMPUTE, BufferBindingType::Storage { read_only: true }),
            buffer_layout(4, COMPUTE, BufferBindingType::Storage { read_only: true }),
            sample(5, COMPUTE, D3),
            sampler_layout(6, COMPUTE, SamplerBindingType::Filtering),
        ],
        light: [
            uniform(FRAGMENT),
            sample(1, FRAGMENT, D3),
            sample(2, FRAGMENT, D2),
            linear(FRAGMENT),
        ],
        integrate: [
            uniform(COMPUTE),
            sample(1, COMPUTE, D2),
            sample(2, COMPUTE, D3),
            linear(COMPUTE),
            storage(4),
            storage(5),
        ],
    }
}

fn composite_entries(multisampled: bool) -> [wgpu::BindGroupLayoutEntry; 4] {
    use wgpu::{
        BufferBindingType, TextureSampleType,
        TextureViewDimension::{D2, D3},
    };
    let uniform = |visibility| buffer_layout(0, visibility, BufferBindingType::Uniform);
    [
        uniform(FRAGMENT),
        wgpu::BindGroupLayoutEntry {
            ty: wgpu::BindingType::Texture {
                sample_type: TextureSampleType::Depth,
                view_dimension: D2,
                multisampled,
            },
            ..texture_layout(1, FRAGMENT, TextureSampleType::Depth, D2)
        },
        texture_layout(2, FRAGMENT, FILTERABLE, D3),
        sampler_layout(3, FRAGMENT, wgpu::SamplerBindingType::Filtering),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_froxel_layouts() {
    use nara_render_core::gpu::PipelineTarget::Compute;
    use nara_render_core::gpu::adapter_matrix::check as matrix;
    let e = fog_layout_entries();
    matrix(Compute, &[&e.inject], (3, 1), "Mali-like-3");
    matrix(Compute, &[&e.integrate], (0, 2), "Mali-like-3");
    matrix(
        crate::gpu::raster_target(0),
        &[&nara_render_3d::scene_lighting_layout_entries(), &e.light],
        (5, 2),
        "Native-6",
    );
    for msaa in [true, false] {
        matrix(
            crate::gpu::raster_target(0),
            &[&composite_entries(msaa)],
            (0, 0),
            "Restricted-1",
        );
    }
    use nara_render_3d::assert_webgpu_core_layout as check;
    let entries = fog_layout_entries();
    check("Froxel inject", &[&entries.inject]);
    use nara_pbr_shader::binding_budget::assert_webgpu_core;
    let inject = assert_webgpu_core("Froxel inject", FROXEL_INJECT(), false);
    assert_eq!(inject[0].1, [1, 1, 3, 1, 1]);
    for shader in [FROXEL_LIGHT(), FROXEL_TEMPORAL_INTEGRATE(), FROXEL_APPLY()] {
        assert!(!assert_webgpu_core("Froxel", shader, false).is_empty());
    }
    let module = naga::front::wgsl::parse_str(FROXEL_INJECT()).unwrap();
    for (binding, bytes) in [
        (1, size_of::<GpuFogVolume>()),
        (3, 8),
        (4, size_of::<GpuNoise>()),
    ] {
        let (_, var) = module
            .global_variables
            .iter()
            .find(|(_, v)| v.binding == Some(naga::ResourceBinding { group: 0, binding }))
            .unwrap();
        let naga::TypeInner::Array { stride, .. } = module.types[var.ty].inner else {
            panic!("expected storage array")
        };
        assert_eq!(stride as usize, bytes);
    }
    check(
        "Froxel light",
        &[
            &nara_render_3d::scene_lighting_layout_entries(),
            &entries.light,
        ],
    );
    check("Froxel integrate", &[&entries.integrate]);
    for multisampled in [false, true] {
        check("Froxel composite", &[&composite_entries(multisampled)]);
    }
}

fn admit_fog(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    variant: u64,
    key: Option<PipelineKey>,
    samples: u32,
) -> Result<(), WgpuRenderError> {
    use nara_render_core::gpu::PipelineTarget::Raster;
    let entries = fog_layout_entries();
    match variant {
        INJECT => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "froxel injection",
            &[&entries.inject],
            crate::shader::builtin::FROXEL_INJECT_CS_MAIN_WORKGROUP_SIZE,
            0,
        ),
        INTEGRATE => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "froxel integration",
            &[&entries.integrate],
            crate::shader::builtin::FROXEL_TEMPORAL_INTEGRATE_CS_MAIN_WORKGROUP_SIZE,
            0,
        ),
        LIGHT => Raster {
            colors: &[FORMAT],
            samples: 1,
            depth: None,
            vertex_buffers: 0,
        }
        .admit(
            device,
            "froxel lighting",
            &[
                &nara_render_3d::scene_lighting_layout_entries(),
                &entries.light,
            ],
        ),
        COMPOSITE => key
            .ok_or(WgpuRenderError::InvalidTarget("missing fog target"))?
            .target(0)
            .admit(
                device,
                "froxel composite",
                &[&composite_entries(samples > 1)],
            ),
        _ => Err(WgpuRenderError::InvalidTarget("unknown fog variant")),
    }
}

impl FogPipelines {
    fn new(device: &wgpu::Device) -> Self {
        let layout = |label, entries: &[_]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let entries = fog_layout_entries();
        let inject_layout = layout("froxel injection", &entries.inject);
        let light_layout = layout("froxel lighting", &entries.light);
        let integrate_layout = layout("froxel integration", &entries.integrate);
        let pipeline_layout = |label, bind_group_layouts: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts,
                immediate_size: 0,
            })
        };
        let apply = [false, true].map(|multisampled| {
            let group = layout("froxel composite", &composite_entries(multisampled));
            let pipeline = pipeline_layout("froxel composite", &[Some(&group)]);
            (group, pipeline)
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_froxel_trilinear_clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            inject_layout,
            light_layout,
            integrate_layout,
            apply,
            composite_shader: shader_module(device, "froxel composite", FROXEL_APPLY()),
            inject_shader: shader_module(device, "froxel injection", FROXEL_INJECT()),
            light_shader: shader_module(device, "froxel lighting", FROXEL_LIGHT()),
            integrate_shader: shader_module(
                device,
                "froxel integration",
                FROXEL_TEMPORAL_INTEGRATE(),
            ),
            inject: None,
            light: None,
            integrate: None,
            composites: HashMap::new(),
            linear,
            periodic: repeat_linear_sampler(device, "froxel periodic noise"),
        }
    }

    fn resident(&self, variant: u64, key: Option<PipelineKey>) -> bool {
        match variant {
            INJECT => self.inject.is_some(),
            LIGHT => self.light.is_some(),
            INTEGRATE => self.integrate.is_some(),
            COMPOSITE => key.is_some_and(|key| self.composites.contains_key(&key)),
            _ => false,
        }
    }

    fn ensure(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        variant: u64,
        key: Option<PipelineKey>,
        samples: u32,
    ) {
        let device = ctx.device;
        let cache = ctx.pipeline_cache;
        let pipeline_layout = |label, bind_group_layouts: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts,
                immediate_size: 0,
            })
        };
        let compute = |label, shader: &wgpu::ShaderModule, layout: &wgpu::BindGroupLayout| {
            let layout = pipeline_layout(label, &[Some(layout)]);
            compute_pipeline(device, cache, shader, Some(&layout), "cs_main")
        };
        match variant {
            INJECT => {
                self.inject.get_or_insert_with(|| {
                    compute("froxel injection", &self.inject_shader, &self.inject_layout)
                });
            }
            INTEGRATE => {
                self.integrate.get_or_insert_with(|| {
                    compute(
                        "froxel integration",
                        &self.integrate_shader,
                        &self.integrate_layout,
                    )
                });
            }
            LIGHT => {
                self.light.get_or_insert_with(|| {
                    nara_render_core::gpu::GpuContext::create_render_pipeline(
                        device,
                        &wgpu::RenderPipelineDescriptor {
                            label: Some("froxel lighting"),
                            layout: Some(&pipeline_layout(
                                "froxel lighting",
                                &[ctx.scene_lighting_layout, Some(&self.light_layout)],
                            )),
                            vertex: wgpu::VertexState {
                                module: &self.light_shader,
                                entry_point: Some("vs_main"),
                                compilation_options: Default::default(),
                                buffers: &[],
                            },
                            primitive: Default::default(),
                            depth_stencil: None,
                            multisample: Default::default(),
                            fragment: Some(wgpu::FragmentState {
                                module: &self.light_shader,
                                entry_point: Some("fs_main"),
                                compilation_options: Default::default(),
                                targets: &[Some(wgpu::ColorTargetState {
                                    format: FORMAT,
                                    blend: None,
                                    write_mask: wgpu::ColorWrites::ALL,
                                })],
                            }),
                            multiview_mask: None,
                            cache,
                        },
                    )
                });
            }
            COMPOSITE => {
                let key = key.expect("composite attachment key");
                self.composites.entry(key).or_insert_with(|| {
                    key.create(
                        device,
                        "froxel composite",
                        &self.composite_shader,
                        if samples == 1 { "fs_main" } else { "fs_msaa" },
                        &self.apply[usize::from(samples > 1)].1,
                        Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        cache,
                    )
                });
            }
            _ => unreachable!(),
        }
    }
}

#[derive(Clone)]
struct TextureBinding {
    view: wgpu::TextureView,
    residency: Option<GpuAllocationId>,
}

impl TextureBinding {
    fn new(view: &wgpu::TextureView, residency: Option<GpuAllocationId>) -> Self {
        Self {
            view: view.clone(),
            residency,
        }
    }
}
type Groups<const N: usize> = ResidencyBindGroupCache<[wgpu::TextureView; N]>;
fn cached_group<const N: usize>(
    cache: &mut Groups<N>,
    textures: [TextureBinding; N],
    create: impl FnOnce(&[TextureBinding; N]) -> wgpu::BindGroup,
) -> wgpu::BindGroup {
    cache.optional(
        textures.each_ref().map(|t| t.view.clone()),
        textures.each_ref().map(|t| t.residency),
        || create(&textures),
    )
}
fn volume_descriptor(width: u32, height: u32, slices: u32) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: slices,
        },
        format: FORMAT,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
        dimension: wgpu::TextureDimension::D3,
        view_dimension: Some(wgpu::TextureViewDimension::D3),
        view_aspect: wgpu::TextureAspect::All,
        sample_count: 1,
        mip_level_count: 1,
    }
}

fn make_volume(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    width: u32,
    height: u32,
    slices: u32,
) -> wgpu::TextureView {
    let descriptor = volume_descriptor(width, height, slices);
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: descriptor.size,
        mip_level_count: descriptor.mip_level_count,
        sample_count: descriptor.sample_count,
        dimension: descriptor.dimension,
        format: descriptor.format,
        usage: descriptor.usage,
        view_formats: &[],
    })
    .create_view(&Default::default())
}

fn atlas_columns(width: u32, slices: u32) -> u32 {
    // With the volume texel budget this also bounds the atlas height below 2048.
    (1024 / width).min(slices)
}

fn make_group(
    stats: Option<&FroxelBindingStats>,
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    if let Some(stats) = stats {
        stats.0.fetch_add(1, Ordering::Relaxed);
    }
    nara_render_core::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries,
        },
    )
}

fn bound_buffer(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn dispatch(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    count: [u32; 3],
) {
    let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(count[0], count[1], count[2]);
}
